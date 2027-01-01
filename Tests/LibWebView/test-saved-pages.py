#!/usr/bin/env python3
#
# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause

"""Pages that are saved when their tab is unloaded, and that go on when the user comes back to it.

An extension unloads and selects the tabs, as WebDriver can't share a profile with a later run. The pages tell the server
of the test how they are.
"""

import base64
import contextlib
import ctypes
import functools
import hashlib
import http.server
import importlib
import itertools
import json
import os
import queue
import re
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

from pathlib import Path

devtools = importlib.import_module("test-devtools-client-follows-the-tab")
webdriver = importlib.import_module("test-webdriver-delete-session")
BiDiConnection = importlib.import_module("test-webdriver-bidi").BiDiConnection
install_extension = importlib.import_module("test-webdriver-user-scripts").install_extension

TIMEOUT = 60

PR_SET_CHILD_SUBREAPER = 36

# A helper gets one of these when the browser is done with it, or from the kernel when the browser is gone.
SIGNALS_THAT_END_HELPERS = (signal.SIGTERM, signal.SIGKILL)

# The last one is no crash, but no less a fault.
MESSAGES_OF_A_CRASH = (
    "VERIFICATION FAILED",
    "ASSERTION FAILED",
    "UNEXPECTED ERROR",
    "panicked at",
    "took a wrong step",
)

MANIFEST = {
    "manifest_version": 2,
    "name": "Saved pages",
    "version": "1",
    "browser_specific_settings": {"gecko": {"id": "saved-pages@extensions.tests.ladybird.org"}},
    "permissions": ["tabs", "browsingData", "http://127.0.0.1/*"],
    "background": {"scripts": ["background.js"]},
}

# The server answers /command once the test has one.
BACKGROUND = """
const server = "http://127.0.0.1:PORT";
const address_of = path => path.startsWith("/") ? server + path : path;
// A tab of the last run is there only once the browser has opened it.
const tab_at = async path => {
    for (;;) {
        const is_the_one = path === "the pinned tab" ? tab => tab.pinned : tab => tab.url === address_of(path);
        const tab = (await browser.tabs.query({})).find(is_the_one);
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
    // The user can come back before the tab is unloaded.
    async start_to_unload({ path }) {
        commands.unload({ path }).catch(() => {});
    },
    async show({ path }) {
        const tab = await browser.tabs.update((await tab_at(path)).id, { active: true });
        return { title: tab.title, discarded: tab.discarded };
    },
    async show_and_go({ path, to }) {
        const { id } = await tab_at(path);
        await Promise.all([browser.tabs.update(id, { active: true }), browser.tabs.update(id, { url: server + to })]);
    },
    async show_and_reload({ path }) {
        const { id } = await tab_at(path);
        await Promise.all([browser.tabs.update(id, { active: true }), browser.tabs.reload(id)]);
    },
    async open({ path }) {
        await browser.tabs.create({ active: true, url: address_of(path) });
    },
    async go({ path, to }) {
        await browser.tabs.update((await tab_at(path)).id, { url: server + to });
    },
    async go_back({ path, steps }) {
        const { id } = await tab_at(path);
        await Promise.all(Array.from({ length: steps }, () => browser.tabs.goBack(id)));
    },
    async reload({ path }) {
        await browser.tabs.reload((await tab_at(path)).id);
    },
    async clear({ options, types }) {
        await browser.browsingData.remove(options, types);
    },
    async pin({ path, pinned = true }) {
        await browser.tabs.update((await tab_at(path)).id, { pinned });
    },
    async close({ path }) {
        const { id } = await tab_at(path);
        const has_another_page_by_now = ({ message }) => message.includes("A tab was not closed");
        while (await browser.tabs.remove(id).then(() => false, error => has_another_page_by_now(error) || Promise.reject(error)));
    },
    // Waits until no other tab of the server is there.
    async wait_for_tabs({ paths }) {
        const is_other = ({ url }) => url.startsWith(server) && !paths.includes(url.slice(server.length));
        while ((await browser.tabs.query({})).some(is_other))
            await new Promise(resolve => setTimeout(resolve, 20));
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
    const life = Math.random();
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
        life,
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
        navigation: [
            performance.getEntriesByType("navigation")[0].type,
            performance.navigation.type,
            chrome.loadTimes().navigationType,
            performance.timing.unloadEventEnd > 0,
        ],
        activation: [
            navigation.activation.navigationType,
            navigation.activation.entry.url,
            navigation.activation.from?.url,
        ],
        is_popup: !menubar.visible,
        heard: heard.splice(0),
        ...window.describe_worker?.(),
    });
    (async () => {
        for (let turn = 1; ; ++turn) {
            while (!reasons.length)
                await new Promise(resolve => wake = resolve);
            const report = { turn, ...describe(reasons.shift()) };
            new Image().src = `/report?${encodeURIComponent(JSON.stringify(report))}`;
        }
    })();
    // On a busy machine, the UI shows a tab that opens in front only after its page has begun to run. That is no return.
    let has_been_away = false;
    for (const name of ["freeze", "resume", "visibilitychange"])
        addEventListener(name, event => {
            has_been_away ||= name !== "visibilitychange" || document.hidden;
            has_been_away || event.stopPropagation();
        }, true);
    const until_it_is_shown = async () => {
        while (document.hidden)
            await new Promise(resolve => addEventListener("visibilitychange", resolve, { capture: true, once: true }));
    };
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
    onload = async () => {
        change();
        change();
        // A page that is loaded again has its entry already.
        if (!location.hash)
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


def wait_until(condition, what, timeout=TIMEOUT, interval=0.05):
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, f"waited in vain until {what}"
        time.sleep(interval)


class Server(webdriver.LocalHTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.pages = {}
        # The answer for a path that has an event here waits for it.
        self.held_paths = {}
        self.requests = queue.Queue()
        self.headers_of_last_request = {}
        self.reports = queue.Queue()
        self.commands = queue.Queue()
        self.answers = queue.Queue()
        self.orders = []
        self.permissions_to_act = queue.Queue()
        self.requests_to_act = queue.Queue()
        self.daemon_threads = True
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def add_page(self, path, more="", headers=(), types_text=True, contents=None, content_type="text/html"):
        headers = [("Content-Type", content_type), *headers]
        if contents:
            self.pages[path] = (contents, headers)
            return
        type_text = 'document.execCommand("insertText", false, "typed by the user");' if types_text else ""
        self.pages[path] = (PAGE.replace("TYPE_TEXT", type_text).replace("MORE", more), headers)

    # The connection of a browser that has ended can look alive for a while and still waits for a command, so it only gets
    # those of its own time.
    def expect_another_browser(self):
        commands_of_last_browser, self.commands = self.commands, queue.Queue()
        commands_of_last_browser.put(None)

    # A page at another host than the usual one goes by its whole address.
    def address_of(self, path):
        return f"http://127.0.0.1:{self.server_port}{path}" if path.startswith("/") else path

    def run(self, name, path, **arguments):
        self.commands.put({"name": name, "path": path, **arguments})
        answer = self.answers.get(timeout=TIMEOUT)
        assert not (isinstance(answer, dict) and "error" in answer), answer
        return answer

    def report(self, path, why):
        report = self.reports.get(timeout=TIMEOUT)
        assert (report["path"], report["why"]) == (path, why), report
        return report

    # For tabs that hear of being shown at their own time.
    def wait_for_report(self, path, why):
        while (report := self.reports.get(timeout=TIMEOUT)) and (report["path"], report["why"]) != (path, why):
            pass
        return report

    def wait_for_report_that_starts_with(self, path, start_of_why):
        while (report := self.reports.get(timeout=TIMEOUT)) and not (
            report["path"] == path and report["why"].startswith(start_of_why)
        ):
            pass
        return report

    def lives_that_reported(self):
        reports = []
        while not self.reports.empty():
            reports.append(self.reports.get_nowait())
        return {report["life"] for report in reports}

    def requests_for_pages(self):
        requests = []
        while not self.requests.empty():
            requests.append(self.requests.get_nowait())
        return requests


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        assert isinstance(self.server, Server)
        self.commands = self.server.commands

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
            if command := self.commands.get():
                self.answer(200, json.dumps(command).encode(), [("Content-Type", "application/json")])
            return None
        if self.path.startswith("/report?"):
            self.answer(204)
            return server.reports.put(json.loads(urllib.parse.unquote(self.path.partition("?")[2])))
        if self.path.startswith("/numbers?"):
            return self.send_numbers(after=int(self.path.partition("?")[2]))
        if self.path.partition("?")[0] == "/act":
            server.requests_to_act.put(self.path)
            server.permissions_to_act.get()
        if self.path not in server.pages:
            return self.answer(204)
        server.requests.put(self.path)
        server.headers_of_last_request[self.path] = self.headers
        page, headers = server.pages[self.path]
        if self.path in server.held_paths:
            server.held_paths[self.path].wait(timeout=TIMEOUT)
        self.answer(200, page.encode(), headers)

    # Over a WebSocket, for as long as it is open.
    def send_numbers(self, after):
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        self.close_connection = True
        with contextlib.suppress(OSError):
            for number in itertools.count(after + 1):
                text = str(number).encode()
                self.wfile.write(bytes([0x81, len(text)]) + text)
                time.sleep(0.02)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.answer(204)
        assert isinstance(self.server, Server)
        if self.path == "/orders":
            return self.server.orders.append(body)
        self.server.answers.put(body)


# A browser that finds its own desktop file asks the desktop if it is the default one, and quits without waiting for
# the answer. The program that it asks with ends by a signal then.
def data_directories_without_desktop_files(directory):
    copies = []
    for source in filter(os.path.isdir, (os.environ.get("XDG_DATA_DIRS") or "/usr/local/share:/usr/share").split(":")):
        copy = directory / f"system-data-{len(copies)}"
        copy.mkdir()
        for entry in Path(source).iterdir():
            if entry.name != "applications":
                (copy / entry.name).symlink_to(entry)
        copies.append(str(copy))
    return {"XDG_DATA_HOME": str(directory / "user-data"), "XDG_DATA_DIRS": ":".join(copies)}


class Browser:
    def __init__(self, binary, directory, server):
        self.binary = binary
        self.environment = {
            **os.environ,
            "QT_QPA_PLATFORM": "offscreen",
            **data_directories_without_desktop_files(directory),
        }
        self.server = server
        self.log = directory / "log"
        self.process = None
        self.use_new_profile(directory / "profile")

    def use_new_profile(self, profile):
        self.profile = profile
        self.profile.mkdir()
        with install_extension(self.profile, MANIFEST) as archive:
            archive.writestr("background.js", BACKGROUND.replace("PORT", str(self.server.server_port)))
        self.change_settings(restorePreviousSession=True)
        self.saved_pages = self.profile / "cache" / "SavedPages"
        self.session_database = self.profile / "data" / "Sessions.db"
        self.crash_reports = self.profile / "data" / "CrashReports"
        self.pid_file = self.profile / "runtime" / "Ladybird.pid"

    def change_settings(self, **changes):
        settings_path = self.profile / "config" / "Settings.json"
        settings_path.write_text(json.dumps({**json.loads(settings_path.read_text()), **changes}))

    def start(self, *paths, environment=None, options=()):
        arguments = [
            self.binary,
            *self.options(),
            "--force-cpu-painting",
            *options,
            *map(self.server.address_of, paths),
        ]
        self.server.expect_another_browser()
        with self.log.open("ab") as log:
            self.process = subprocess.Popen(
                arguments,
                env={**self.environment, **(environment or {})},
                stdout=log,
                stderr=log,
                start_new_session=True,
            )

    def options(self):
        return f"--profile-path={self.profile}", "--enable-page-snapshots", "--expose-internals-object"

    @contextlib.contextmanager
    def under_webdriver(self):
        driver = Path(self.binary).with_name("ladybird-driver")
        self.server.expect_another_browser()
        with self.log.open("w+b") as log:
            self.process, port = webdriver.launch_webdriver(
                str(driver), *self.options(), output=log, stderr=log, env=self.environment, start_new_session=True
            )
        capabilities = {"alwaysMatch": {"ladybird:headless": False, "webSocketUrl": True}}
        status, payload, response = webdriver.request(port, "POST", "/session", {"capabilities": capabilities})
        assert status == 200, response
        session = f"/session/{payload['value']['sessionId']}"
        with contextlib.closing(BiDiConnection(payload["value"]["capabilities"]["webSocketUrl"])) as bidi:
            yield lambda method, path, body=None: webdriver.request(port, method, session + path, body), bidi
        (browser_process,) = Path(f"/proc/{self.process.pid}/task/{self.process.pid}/children").read_text().split()

        def browser_is_running():
            # An ended browser is a zombie without a command line until the driver collects it.
            with contextlib.suppress(FileNotFoundError, ProcessLookupError):
                return Path(f"/proc/{browser_process}/cmdline").read_bytes() != b""
            return False

        assert browser_is_running(), "the browser has ended by itself"
        status, _, response = webdriver.request(port, "DELETE", session)
        assert status == 200, response
        wait_until(lambda: not browser_is_running(), "the browser has ended")
        self.kill()

    def stop(self):
        assert self.process
        self.process.terminate()
        status = self.process.wait(timeout=TIMEOUT)
        self.check_that_no_process_crashed()
        assert status == 0, status
        assert not self.pid_file.exists(), "the browser did not end in order"
        self.process = None

    def kill(self):
        self.send_kill_signal()
        self.check_that_no_process_crashed()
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

    def forget_that_it_was_killed(self):
        # The browser restores nothing by itself after two unclean ends in a row.
        with contextlib.closing(sqlite3.connect(self.session_database)) as database, database:
            database.execute("UPDATE SessionLifecycle SET consecutive_unclean_exits = 0")

    def kill_and_start_again(self):
        self.kill()
        self.forget_that_it_was_killed()
        self.start()

    def renderers_of_failed_loads(self):
        # A renderer says so as the last thing it does.
        log = self.log.read_text(errors="replace")
        return re.findall(r"\((\d+)\).*: This process ends, since the saved page did not load", log)

    def wait_until_renderer_of_failed_load_ended(self):
        (process,) = self.renderers_of_failed_loads()
        wait_until(lambda: not Path(f"/proc/{process}").exists(), "the renderer of the page has ended")

    # Those of workers as well.
    def renderers(self):
        assert self.process
        renderers = []
        for process in filter(str.isdigit, os.listdir("/proc")):
            with contextlib.suppress(OSError):
                is_ours = os.getsid(int(process)) == self.process.pid
                if is_ours and Path(f"/proc/{process}/comm").read_text() == "ladybird-render\n":
                    renderers.append(int(process))
        return renderers

    @contextlib.contextmanager
    def stopped_browser_process(self):
        assert self.process
        session = self.process.pid

        def is_the_one(process):
            with contextlib.suppress(OSError):
                is_of_this_browser = os.getsid(int(process)) == session
                return is_of_this_browser and Path(f"/proc/{process}/comm").read_text() == "ladybird-hub\n"

        (process,) = filter(is_the_one, filter(str.isdigit, os.listdir("/proc")))
        os.kill(int(process), signal.SIGSTOP)
        try:
            yield
        finally:
            os.kill(int(process), signal.SIGCONT)

    # A renderer has the file open for a few milliseconds only, so this can miss it.
    def stop_renderer_that_reads(self, file):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            for process in self.renderers():
                with contextlib.suppress(OSError):
                    files = (os.readlink(entry.path) for entry in os.scandir(f"/proc/{process}/fd"))
                    if any(name.removesuffix(" (deleted)") == str(file) for name in files):
                        os.kill(process, signal.SIGSTOP)
                        return process
        return None

    def files(self, extension="page"):
        return sorted(self.saved_pages.glob(f"*.{extension}"))

    def wait_for_record(self):
        # The browser saves a hidden page after some seconds, and tells nobody.
        wait_until(lambda: self.files("record"), "the page is saved")

    def wait_for_session(self, url, column):
        # The browser writes its tabs every few seconds. A tab that is pinned, or selected, has a 1 in the column.
        def is_written():
            with contextlib.closing(sqlite3.connect(self.session_database)) as database:
                query = f"""
                    SELECT 1 FROM SessionTabs JOIN Sessions ON session_id = Sessions.id
                    WHERE active_url = ? AND {column}
                """
                return database.execute(query, (self.server.address_of(url),)).fetchone()

        wait_until(is_written, f"{url} is in the session")


SAVES_HIDDEN_PAGES_SOON = {"LADYBIRD_SECONDS_HIDDEN_BEFORE_PAGE_IS_SAVED_FOR_TESTING": "1"}


@contextlib.contextmanager
def running_browser(binary, *paths, pages, environment=None):
    with tempfile.TemporaryDirectory(prefix="ladybird-saved-pages-") as directory:
        server = Server()
        for path, arguments in pages.items():
            server.add_page(path, **arguments)
        browser = Browser(binary, Path(directory), server)
        browser.environment.update(environment or {})
        try:
            if paths:
                browser.start(*paths)
            yield browser, server
            # What a test did to a page can still be in the way of a browser that ends.
            if browser.process:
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
    for name in ("note", "text", "scroll", "history", "state", "session", "navigation", "activation", "is_popup"):
        assert after[name] == before[name], (name, before, after)
    assert after["heard"] == ["hidden", "freeze", "resume", "visible"], after


def unload_and_show_page(browser, server):
    assert server.run("unload", "/page#pushed") is True
    assert len(browser.files()) == 1
    server.run("show", "/page#pushed")
    return server.report("/page", "shown")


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


def test_reloaded_page_goes_on(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        first_life = server.report("/page", "loaded")
        assert first_life["navigation"] == ["navigate", 0, "Other", False], first_life
        server.run("reload", "/page#pushed")
        before = server.report("/page", "loaded")
        assert before["navigation"] == ["reload", 1, "Reload", True], before
        assert server.run("unload", "/page#pushed") is True
        server.run("show", "/page#pushed")
        after = server.report("/page", "shown")
        check_that_page_went_on(before, after)
        assert server.requests_for_pages() == ["/page", "/page"]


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
            after = unload_and_show_page(browser, server)
            check_that_page_went_on(before, after)
            assert after["frame"] == before["frame"] + 1, after
            before = after
        assert server.requests_for_pages() == ["/page", "/frame"]


def test_page_goes_on_with_frames_that_were_created_while_others_navigated(binary):
    creates_frames_while_others_navigate = """
        const add_frame = attributes => {
            const element = Object.assign(document.createElement("iframe"), attributes);
            document.body.append(element);
            return element.contentDocument.body;
        };
        const written_bodies = [];
        window.count_dots = () => written_bodies.map(body => {
            body.append(".");
            return body.textContent.length;
        }).join("");
        let loads = 0;
        const tell_once_all_are_there = () => {
            if (loads === 12 && written_bodies.length === 30)
                tell("framed");
        };
        const onload = () => {
            ++loads;
            tell_once_all_are_there();
        };
        for (let i = 0; i < 12; ++i)
            add_frame({ src: "/frame", onload });
        const write_into_new_frame = () => {
            written_bodies.push(add_frame({}));
            tell_once_all_are_there();
            if (written_bodies.length < 30)
                setTimeout(write_into_new_frame);
        };
        write_into_new_frame();
        return;
    """
    pages = {
        "/page": {"more": creates_frames_while_others_navigate},
        "/frame": {"contents": "<!doctype html><script>window.count = () => parent.count_dots();</script>"},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "framed")
        assert before["frame"] == "1" * 30, before
        after = unload_and_show_page(browser, server)
        check_that_page_went_on(before, after)
        assert after["frame"] == "2" * 30, after
        assert server.requests_for_pages() == ["/page", *["/frame"] * 12]


def test_page_goes_on_with_ranges_over_what_a_root_has(binary):
    has_ranges = """
        const shadow_root = document.body.appendChild(document.createElement("div")).attachShadow({ mode: "open" });
        const roots = [document, shadow_root, document.createElement("template").content, new DocumentFragment()];
        const ranges = roots.map(root => {
            if (root !== document)
                root.append("one", "two");
            const range = document.createRange();
            range.selectNodeContents(root);
            return range;
        });
        getSelection().setBaseAndExtent(shadow_root, 1, shadow_root, 2);
        const offsets = () => {
            const [selected] = getSelection().getComposedRanges({ shadowRoots: [shadow_root] });
            const is_in_shadow_root = selected.startContainer === shadow_root && selected.endContainer === shadow_root;
            return [...ranges, is_in_shadow_root && selected].map(range => [range.startOffset, range.endOffset]);
        };
        document.addEventListener("resume", () => {
            heard.push(offsets());
            // The ranges follow what happens to their nodes.
            for (const root of roots)
                root.prepend(document.createComment(""));
            heard.push(offsets());
        });
    """
    with running_browser(binary, "/page", pages={"/page": {"more": has_ranges}}) as (browser, server):
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        server.run("show", "/page#pushed")
        heard = server.report("/page", "shown")["heard"]
        before_insertions = [*[[0, 2]] * 4, [1, 2]]
        after_insertions = [*[[0, 3]] * 4, [2, 3]]
        assert heard == ["hidden", "freeze", "resume", before_insertions, after_insertions, "visible"], heard
        assert server.requests_for_pages() == ["/page"]


def count_from(number):
    return {"contents": f"<!doctype html><script>let calls = {number}; window.count = () => ++calls;</script>"}


def test_page_goes_on_after_navigations_of_its_frame_ended(binary):
    # The server answers the last navigation with no document.
    navigates_frame = """
        const frame = document.createElement("iframe");
        frame.src = "/frame";
        frame.onload = () => {
            frame.onload = () => {
                frame.contentWindow.location.replace("/nothing");
                tell("navigated");
            };
            frame.contentWindow.location.replace("/other-frame");
        };
        document.body.append(frame);
        return;
    """
    pages = {"/page": {"more": navigates_frame}, "/frame": count_from(0), "/other-frame": count_from(100)}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "navigated")
        assert before["frame"] == 101, before
        after = unload_and_show_page(browser, server)
        check_that_page_went_on(before, after)
        assert after["frame"] == 102, after
        assert server.requests_for_pages() == ["/page", "/frame", "/other-frame"]


def test_page_waits_for_a_navigation_of_its_frame(binary):
    navigates_frame = """
        const frame = document.createElement("iframe");
        frame.src = "/frame";
        frame.onload = () => {
            frame.onload = null;
            frame.contentWindow.location.replace("/slow-frame");
            tell("navigates");
        };
        document.body.append(frame);
        return;
    """
    pages = {"/page": {"more": navigates_frame}, "/frame": count_from(0), "/slow-frame": count_from(100)}
    with running_browser(binary, pages=pages) as (browser, server):
        answer_may_come = server.held_paths["/slow-frame"] = threading.Event()
        browser.start("/page")
        before = server.report("/page", "navigates")
        threading.Timer(0.5, answer_may_come.set).start()
        # The browser gives a page two seconds to come to rest.
        assert server.run("unload", "/page#pushed") is True
        assert answer_may_come.is_set()
        assert len(browser.files()) == 1
        server.run("show", "/page#pushed")
        after = server.report("/page", "shown")
        check_that_page_went_on(before, after)
        assert after["frame"] == 101, after
        assert server.requests_for_pages() == ["/page", "/frame", "/slow-frame"]


def test_frame_of_saved_page_navigates_and_goes_back(binary):
    navigates_frame_once_shown = """
        const frame = document.createElement("iframe");
        frame.src = "/frame";
        frame.onload = () => {
            const path = frame.contentWindow.location.pathname;
            // The browser counts the entry of a frame a little later than the frame has its document.
            const entries = path === "/other-frame" ? 3 : 2;
            const tell_once_counted = () => history.length < entries ? setTimeout(tell_once_counted) : tell(`has ${path}`);
            tell_once_counted();
        };
        document.body.append(frame);
        document.addEventListener("visibilitychange", () => {
            if (document.visibilityState !== "visible")
                return;
            const go = () => frame.contentWindow.location = "/other-frame";
            next_frame(() => next_frame(() => next_frame(go)));
        });
        return;
    """
    pages = {
        "/page": {"more": navigates_frame_once_shown},
        "/frame": count_from(0),
        "/other-frame": count_from(100),
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "has /frame")
        assert (before["frame"], before["history"]) == (1, 2), before
        shown = unload_and_show_page(browser, server)
        check_that_page_went_on(before, shown)
        assert shown["frame"] == 2, shown
        moved = server.report("/page", "has /other-frame")
        assert (moved["life"], moved["frame"], moved["history"]) == (before["life"], 101, 3), moved
        server.run("go_back", "/page#pushed", steps=1)
        after = server.report("/page", "has /frame")
        assert (after["life"], after["frame"], after["history"]) == (before["life"], 1, 3), after


def test_frames_of_saved_page_reload_as_they_loaded(binary):
    # The page has another base URL and another policy by the time that it is saved.
    reloads_frames_once_shown = """
        const base = document.createElement("base");
        base.href = "/deeper/";
        const policy = document.createElement("meta");
        policy.httpEquiv = "Content-Security-Policy";
        policy.content = "connect-src 'none'";
        document.head.append(base);

        const script_of_written_frame = "fetch('/nothing').then(() => parent.wrote('it may connect'), parent.wrote)";
        const elements = [
            { src: "/frame" },
            { src: "/private-frame", referrerPolicy: "no-referrer" },
            { srcdoc: `<script>${script_of_written_frame}<\\/script>` },
        ].map(attributes => Object.assign(document.createElement("iframe"), attributes));
        let loads = 0;
        const did_load = what => {
            if (++loads === elements.length) {
                base.remove();
                document.head.append(policy);
                tell("loaded");
            } else if (loads === 2 * elements.length) {
                tell(`${what}, base URL ${frames[2].document.baseURI}`);
            }
        };
        let answer_of_written_frame;
        window.wrote = answer => {
            answer_of_written_frame = answer;
            did_load(answer);
        };
        elements[0].onload = elements[1].onload = () => did_load(answer_of_written_frame);
        document.body.append(...elements);
        document.addEventListener("visibilitychange", () => {
            if (document.visibilityState !== "visible")
                return;
            const reload = () => elements.forEach(element => element.contentWindow.location.reload());
            next_frame(() => next_frame(() => next_frame(reload)));
        });
        return;
    """
    frames = ("/frame", "/private-frame")
    pages = {"/page": {"more": reloads_frames_once_shown}, **{path: count_from(0) for path in frames}}
    for is_loaded_in_the_next_run in (False, True):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            if is_loaded_in_the_next_run:
                before = unload_for_next_run(browser, server)
                browser.kill_and_start_again()
            else:
                before = server.report("/page", "loaded")
                assert server.run("unload", "/page#pushed") is True
            first_requests = {path: server.headers_of_last_request.pop(path) for path in frames}
            origin = f"http://127.0.0.1:{server.server_port}"
            assert [request["Referer"] for request in first_requests.values()] == [f"{origin}/page", None]
            server.run("show", "/page#pushed")
            check_that_page_went_on(before, server.report("/page", "shown"))
            server.report("/page", f"it may connect, base URL {origin}/deeper/")
            for path, first_request in first_requests.items():
                request = server.headers_of_last_request[path]
                for name in ("Referer", "Sec-Fetch-Site"):
                    assert request[name] == first_request[name], (path, name, first_request[name], request[name])


def test_page_whose_frame_made_a_history_entry_is_loaded_again(binary):
    navigates_frame_once = """
        const frame = document.createElement("iframe");
        frame.src = "/frame";
        // The browser counts the entry of a frame a little later than the frame has its document.
        const entries = sessionStorage.getItem("navigated") ? 2 : 3;
        const tell_once_counted = () => history.length < entries ? setTimeout(tell_once_counted) : tell("framed");
        frame.onload = () => {
            if (sessionStorage.getItem("navigated"))
                return tell_once_counted();
            sessionStorage.setItem("navigated", "yes");
            frame.contentWindow.location = "/other-frame";
        };
        onpopstate = () => tell("went back");
        document.body.append(frame);
        return;
    """
    pages = {
        "/page": {"more": navigates_frame_once, "types_text": False},
        "/frame": count_from(0),
        "/other-frame": count_from(100),
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "framed")
        assert (before["frame"], before["history"]) == (101, 3), before
        assert server.run("unload", "/page#pushed") is True
        assert browser.files() == []
        server.run("show", "/page#pushed")
        loaded = server.report("/page", "framed")
        # The entry of the frame went with the document that the frame had.
        assert (loaded["frame"], loaded["history"]) == (1, 2), loaded
        server.run("go_back", "/page#pushed", steps=1)
        after = server.report("/page", "went back")
        assert (after["life"], after["frame"]) == (loaded["life"], 2), after
        assert server.requests_for_pages() == ["/page", "/frame", "/other-frame", "/page", "/frame"]


# The numbers go both ways all the time, so that one that is lost, there twice or out of order shows.
COUNTS_WITH_PAGES = """
    const life = Math.random();
    const count_with = port => {
        let sent = 0;
        let expected = 0;
        let is_in_order = true;
        port.onmessage = ({ data }) => {
            if (data === "close")
                close();
            is_in_order &&= data === expected++;
        };
        setInterval(() => port.postMessage({ life, number: sent++, expected, is_in_order }), 5);
    };
    if (self.DedicatedWorkerGlobalScope)
        count_with(self);
    self.onconnect = ({ ports }) => count_with(ports[0]);
"""


def counts_with(worker):
    return {
        "types_text": False,
        "more": f"""
            window.port = {worker};
            let sent = 0;
            let expected = 0;
            let is_in_order = true;
            let last;
            port.onmessage = ({{ data }}) => {{
                is_in_order &&= data.number === expected++ && data.is_in_order && data.expected <= sent;
                last = data;
                if (expected === 20)
                    tell("counted");
            }};
            setInterval(() => port.postMessage(sent++), 5);
            window.describe_worker = () => ({{
                is_in_order,
                count: expected,
                count_of_worker: last?.expected,
                worker_life: last?.life,
            }});
            return;
        """,
    }


COUNTS_WITH_WORKER = counts_with('new Worker("/worker.js")')
COUNTS_WITH_SHARED_WORKER = counts_with('new SharedWorker("/worker.js").port')
COUNTING_WORKER = {"contents": COUNTS_WITH_PAGES, "content_type": "text/javascript"}


def check_that_page_and_worker_went_on(before, after):
    for name in ("life", "worker_life"):
        assert after[name] == before[name], (name, before, after)
    assert before["is_in_order"] and after["is_in_order"], (before, after)
    for name in ("turn", "count", "count_of_worker"):
        assert after[name] > before[name], (name, before, after)


def test_copy_of_a_page_has_its_workers(binary):
    with running_browser(binary, pages={"/worker.js": COUNTING_WORKER}) as (browser, server):
        path = browser.profile.with_name("saved-page")
        result = path.with_name("saved-page.result")
        saves_itself = f"""
            const timer = setInterval(() => {{
                if (describe_worker().count < 30)
                    return;
                clearInterval(timer);
                internals.savePage("{path}");
            }}, 5);
        """
        for kind, page in (("dedicated", COUNTS_WITH_WORKER), ("shared", COUNTS_WITH_SHARED_WORKER)):
            browser.use_new_profile(browser.profile.with_name(f"profile-{kind}"))
            server.add_page("/page", more=saves_itself + page["more"], types_text=False)
            # NB: A renderer in its sandbox can't write the file.
            browser.start("/page", options=["--disable-sandbox"])
            before = server.report("/page", "counted")
            wait_until(result.exists, "the page is saved")
            assert result.read_text().startswith("saved "), result.read_text()
            server.report("/page", "resumed")
            browser.kill()
            result.unlink()
            assert server.requests_for_pages() == ["/page", "/worker.js"]

            browser.start("/page#pushed", environment={"LADYBIRD_LOAD_PAGE": str(path)}, options=["--disable-sandbox"])
            check_that_page_and_worker_went_on(before, server.report("/page", "resumed"))
            assert server.requests_for_pages() == []
            browser.stop()


def test_page_goes_on_with_its_worker(binary):
    pages = {"/page": COUNTS_WITH_WORKER, "/worker.js": COUNTING_WORKER}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "counted")
        for _ in range(3):
            after = unload_and_show_page(browser, server)
            check_that_page_and_worker_went_on(before, after)
            before = after
        assert server.requests_for_pages() == ["/page", "/worker.js"]


@contextlib.contextmanager
def pages_that_share_a_worker(binary, environment=None, worker=COUNTING_WORKER):
    pages = {"/page": COUNTS_WITH_SHARED_WORKER, "/other": COUNTS_WITH_SHARED_WORKER, "/worker.js": worker}
    with running_browser(binary, pages=pages) as (browser, server):
        browser.start("/page", environment=environment)
        before = {"/page": server.report("/page", "counted")}
        server.run("open", "/other")
        before["/other"] = server.report("/other", "counted")
        assert before["/page"]["worker_life"] == before["/other"]["worker_life"], before
        assert server.requests_for_pages() == ["/page", "/worker.js", "/other"]
        yield browser, server, before


def show_and_check(server, before, *paths):
    for path in paths:
        server.run("show", f"{path}#pushed")
        after = server.report(path, "shown")
        check_that_page_and_worker_went_on(before[path], after)
        before[path] = after


def test_page_hears_what_its_shared_worker_sent_while_it_was_away(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        for _ in range(3):
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == 1
            time.sleep(0.5)
            show_and_check(server, before, "/page", "/other")
        assert server.requests_for_pages() == []


LISTENS_TO_SERVER = """
    const listen_to_server = on_number => {
        const socket = new WebSocket(`ws://${location.host}/numbers?${listen_to_server.last_number}`);
        socket.onopen = () => ++listen_to_server.connection_count;
        socket.onmessage = ({ data }) => on_number(listen_to_server.last_number = Number(data));
        socket.onclose = () => setTimeout(() => listen_to_server(on_number), 50);
    };
    listen_to_server.last_number = 0;
    listen_to_server.connection_count = 0;
"""

HEARS_FROM_SERVER_ITSELF_AND_THROUGH_SHARED_WORKER = {
    "more": LISTENS_TO_SERVER
    + """
        const numbers = { page: [], worker: [] };
        let connection_count_of_worker, worker_life;
        let is_heard = () => {};
        const hear = (name, number) => {
            numbers[name].push(number);
            is_heard();
        };
        const wait_for_more = async count => {
            const counts = Object.values(numbers).map(list => list.length + count);
            while (!Object.values(numbers).every((list, index) => list.length >= counts[index]))
                await new Promise(resolve => { is_heard = resolve; });
        };
        listen_to_server(number => hear("page", number));
        new SharedWorker("/worker.js").port.onmessage = ({ data }) => {
            ({ connection_count: connection_count_of_worker, life: worker_life } = data);
            hear("worker", data.number);
        };
        const all_follow = list => list.every((number, index) => !index || number === list[index - 1] + 1);
        window.describe_worker = () => ({
            count: numbers.page.length,
            count_of_worker: numbers.worker.length,
            is_in_order: Object.values(numbers).every(all_follow),
            connection_count: listen_to_server.connection_count,
            connection_count_of_worker,
            worker_life,
        });
        for (const name of ["resume", "visibilitychange"]) {
            document.addEventListener(name, async () => {
                if (document.visibilityState !== "visible")
                    return;
                await wait_for_more(20);
                tell("hears more");
            });
        }
        await wait_for_more(5);
    """,
}

PASSES_ON_WHAT_SERVER_SAYS = {
    "contents": LISTENS_TO_SERVER
    + """
        const life = Math.random();
        const ports = [];
        onconnect = ({ ports: [port] }) => ports.push(port);
        listen_to_server(number => {
            for (const port of ports)
                port.postMessage({ number, life, connection_count: listen_to_server.connection_count });
        });
    """,
    "content_type": "text/javascript",
}


def test_page_whose_shared_worker_listens_to_the_server_comes_back(binary):
    page = HEARS_FROM_SERVER_ITSELF_AND_THROUGH_SHARED_WORKER
    pages = {"/page": page, "/other": page, "/worker.js": PASSES_ON_WHAT_SERVER_SAYS}
    for has_other_tab in (False, True):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = server.report("/page", "loaded")
            if has_other_tab:
                server.run("open", "/other")
                other = server.wait_for_report("/other", "loaded")
                assert other["worker_life"] == before["worker_life"], (before, other)

            def check_that_page_came_back():
                nonlocal before
                after = server.wait_for_report("/page", "hears more")
                check_that_page_and_worker_went_on(before, after)
                assert after["text"] == "typed by the user", after
                assert after["connection_count"] == before["connection_count"] + 1, (before, after)
                before = after

            for _ in range(2):
                connection_count_of_worker = before["connection_count_of_worker"]
                if has_other_tab:
                    assert server.run("unload", "/page#pushed") is True
                else:
                    unload_pages_and_wait_for_worker(browser, server, "/page")
                server.run("show", "/page#pushed")
                check_that_page_came_back()
                # The worker goes on for the other tab, and so does its connection.
                assert before["connection_count_of_worker"] == connection_count_of_worker + (not has_other_tab), before
                if has_other_tab:
                    server.run("show", "/other#pushed")
            pin_unloaded_page(browser, server)
            for _ in range(2):
                browser.stop()
                browser.start()
                server.run("show", "/page#pushed")
                check_that_page_came_back()
            assert server.requests_for_pages() == ["/page", "/worker.js", *(["/other"] if has_other_tab else [])]


def count_of_saved_shared_workers(browser):
    return browser.log.read_text(errors="replace").count("Saved the shared worker")


# Returns the file of the worker.
def unload_pages_and_wait_for_worker(browser, server, *paths):
    count_before = count_of_saved_shared_workers(browser)
    for path in paths:
        assert server.run("unload", f"{path}#pushed") is True
    # The worker is saved some time after its last page, and tells nobody.
    wait_until(lambda: count_of_saved_shared_workers(browser) > count_before, "the shared worker is saved")
    wait_until(lambda: browser.files("worker"), "a later run has the shared worker")
    (record,) = browser.files("worker")
    return record.with_suffix(".page")


def test_shared_worker_is_away_with_all_of_its_pages(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        for paths in (("/page", "/other"), ("/other", "/page")):
            unload_pages_and_wait_for_worker(browser, server, "/page", "/other")
            show_and_check(server, before, *paths)
            assert browser.files("worker") == []
        assert server.requests_for_pages() == []


def test_shared_worker_goes_on_after_a_kill_and_a_quit(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        unload_pages_and_wait_for_worker(browser, server, "/page", "/other")
        wait_until(lambda: len(browser.files("record")) == 2, "a later run has both pages")
        for path in before:
            server.run("pin", f"{path}#pushed")
            browser.wait_for_session(f"{path}#pushed", "pinned")
        browser.kill_and_start_again()
        show_and_check(server, before, "/other", "/page")
        browser.stop()
        assert len(browser.files("worker")) == 1
        browser.start()
        server.report("/page", "resumed")
        show_and_check(server, before, "/other", "/page")
        assert server.requests_for_pages() == []


def test_browser_quits_while_a_page_comes_back_to_its_shared_worker(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        for path in before:
            browser.wait_for_session(f"{path}#pushed", "1")
        browser.stop()
        browser.start()
        # The page that the user saw last wakes the worker, while the other tab is only an entry of the session.
        server.report("/other", "resumed")
        (file,) = browser.files()
        # The browser selects the other tab then.
        server.commands.put({"name": "close", "path": "/other#pushed"})
        if renderer := browser.stop_renderer_that_reads(file):
            threading.Timer(0.2, os.kill, (renderer, signal.SIGCONT)).start()
        browser.stop()
        server.lives_that_reported()
        browser.start()
        while (report := server.reports.get(timeout=TIMEOUT))["path"] != "/page":
            pass
        check_that_page_and_worker_went_on(before["/page"], report)
        assert server.requests_for_pages() == []


def test_shared_workers_that_lead_to_each_other_go_on_after_a_quit(binary):
    has_two_workers = """
        const [one, two] = ["one", "two"].map(name => new SharedWorker("/worker.js", name).port);
        const hears_from = port => new Promise(resolve => { port.onmessage = ({ data }) => resolve(data); });
    """
    connects_them = """
        const ask = async () => {
            one.postMessage("ask");
            return (await hears_from(one)).join();
        };
        const { port1, port2 } = new MessageChannel();
        one.postMessage(port1, [port1]);
        two.postMessage(port2, [port2]);
        await Promise.all([hears_from(one), hears_from(two)]);
        let lives = await ask();
        window.describe_worker = () => ({ worker_life: lives });
        document.addEventListener("resume", async () => {
            lives = await ask();
            tell("asked");
        });
    """
    # No file has a lock, so the next run does not get this page.
    has_lock = """
        await Promise.all([one, two].map(port => {
            port.postMessage("ask");
            return hears_from(port);
        }));
        await new Promise(resolve => navigator.locks.request("lock", () => new Promise(resolve)));
    """
    answers_for_both = """
        const life = Math.random();
        onconnect = ({ ports: [port] }) => {
            port.onmessage = ({ data }) => {
                if (data === "ask") {
                    other.onmessage = ({ data }) => data === "ask" ? other.postMessage(life) : port.postMessage([life, data]);
                    return other.postMessage("ask");
                }
                self.other = data;
                other.onmessage = () => other.postMessage(life);
                port.postMessage("ready");
            };
        };
    """
    pages = {
        "/page": {"more": has_two_workers + connects_them, "types_text": False},
        "/other": {"more": has_two_workers + has_lock, "types_text": False},
        "/worker.js": {"contents": answers_for_both, "content_type": "text/javascript"},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("open", "/other")
        server.report("/other", "loaded")
        assert server.run("unload", "/page#pushed") is True
        # The next run opens a pinned tab without being asked to.
        server.run("pin", "/page#pushed")
        browser.wait_for_session("/page#pushed", "pinned")
        browser.stop()
        assert len(browser.files("worker")) == 2
        browser.start()
        after = server.wait_for_report("/page", "asked")
        for name in ("life", "worker_life"):
            assert after[name] == before[name], (name, before, after)


def test_new_page_gets_another_worker_if_the_tab_of_the_last_run_is_gone(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        unload_pages_and_wait_for_worker(browser, server, "/page", "/other")
        browser.kill()
        with contextlib.closing(sqlite3.connect(browser.session_database)) as database, database:
            database.execute("DELETE FROM SessionTabs")
        browser.forget_that_it_was_killed()
        server.add_page("/new", **COUNTS_WITH_SHARED_WORKER)
        browser.start("/new")
        assert server.report("/new", "counted")["worker_life"] != before["/page"]["worker_life"]
        assert browser.files("worker") == []


def test_shared_worker_that_has_no_room_goes_on(binary):
    with pages_that_share_a_worker(binary) as (browser, server, _):
        size_of_worker = unload_pages_and_wait_for_worker(browser, server, "/page", "/other").stat().st_size
        size_of_all = sum(file.stat().st_size for file in browser.files())
    limit = {"LADYBIRD_SAVED_PAGES_SIZE_FOR_TESTING": str(size_of_all - size_of_worker // 2)}
    with pages_that_share_a_worker(binary, limit) as (browser, server, before):
        for path in before:
            assert server.run("unload", f"{path}#pushed") is True
        wait_until(
            lambda: "/worker.js is not saved: NoRoomForItsFile" in browser.log.read_text(errors="replace"),
            "the shared worker finds no room",
        )
        assert len(browser.files()) == 2
        show_and_check(server, before, "/page", "/other")
        assert server.requests_for_pages() == []


def test_shared_worker_that_leads_to_another_one_leaves_no_file(binary):
    connects_two_workers = """
        window.workers = ["one", "two"].map(name => new SharedWorker("/worker.js", name));
        const { port1, port2 } = new MessageChannel();
        for (const [index, port] of [port1, port2].entries()) {
            workers[index].port.postMessage(port, [port]);
            await new Promise(resolve => { workers[index].port.onmessage = resolve; });
        }
    """
    keeps_port = """
        onconnect = ({ ports: [port] }) => {
            port.onmessage = ({ data }) => {
                self.portToOtherWorker = data;
                port.postMessage("has it");
            };
        };
    """
    pages = {
        "/page": {"more": connects_two_workers},
        "/worker.js": {"contents": keeps_port, "content_type": "text/javascript"},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        files_of_page = browser.files()
        goes_on = "is not saved: a port of it leads to somebody who is not away"
        wait_until(lambda: browser.log.read_text(errors="replace").count(goes_on) >= 2, "both workers go on")
        assert browser.files() == files_of_page
        server.run("show", "/page#pushed")
        assert server.report("/page", "shown")["life"] == before["life"]


def test_shared_worker_goes_on_with_others_if_a_page_ends_while_it_comes_back(binary):
    takes_long_to_load = """
        const much = crypto.getRandomValues(new Uint8Array(65536));
        self.more = Array.from({ length: 1000 }, () => much.slice());
    """
    worker = {**COUNTING_WORKER, "contents": COUNTING_WORKER["contents"] + takes_long_to_load}
    with pages_that_share_a_worker(binary, worker=worker) as (browser, server, before):
        renderer = None
        while not renderer:
            file = unload_pages_and_wait_for_worker(browser, server, "/page", "/other")
            server.commands.put({"name": "show", "path": "/other#pushed"})
            renderer = browser.stop_renderer_that_reads(file)
            server.answers.get(timeout=TIMEOUT)
            if not renderer:
                before["/other"] = server.report("/other", "shown")
        os.kill(renderer, signal.SIGKILL)
        show_and_check(server, before, "/page")


# The worker is in a process of its own then.
def test_shared_worker_of_a_cross_origin_isolated_page_goes_on(binary):
    page = {
        "types_text": False,
        "more": "if (!crossOriginIsolated) throw new Error();" + COUNTS_WITH_SHARED_WORKER["more"],
        "headers": [("Cross-Origin-Opener-Policy", "same-origin"), ("Cross-Origin-Embedder-Policy", "require-corp")],
    }
    with running_browser(binary, "/page", pages={"/page": page, "/worker.js": COUNTING_WORKER}) as (browser, server):
        before = {"/page": server.report("/page", "counted")}
        assert server.requests_for_pages() == ["/page", "/worker.js"]
        for _ in range(2):
            unload_pages_and_wait_for_worker(browser, server, "/page")
            show_and_check(server, before, "/page")
        assert server.requests_for_pages() == []


def test_shared_worker_that_lets_too_much_wait_goes_on(binary):
    sends_much = """
        const { port } = new SharedWorker("/worker.js");
        await new Promise(resolve => { port.onmessage = resolve; });
        port.postMessage(new Uint8Array(20 << 20));
    """
    # A port that nobody starts keeps what it gets.
    keeps_all = 'onconnect = ({ ports }) => { self.port = ports[0]; port.postMessage("ready"); };'
    pages = {
        "/page": {"more": sends_much},
        "/worker.js": {"contents": keeps_all, "content_type": "text/javascript"},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        goes_on = "/worker.js is not saved: too much waits for it"
        wait_until(lambda: goes_on in browser.log.read_text(errors="replace"), "the shared worker goes on")
        assert len(browser.files()) == 1
        server.run("show", "/page#pushed")
        assert server.report("/page", "shown")["life"] == before["life"]


def test_page_goes_on_if_its_shared_worker_ends_while_it_is_saved(binary):
    ends_once_it_may = """
        onconnect = ({ ports: [port] }) => {
            port.postMessage("ready");
            self.ending ??= fetch("/act").then(() => close());
        };
    """
    has_much = "window.much = crypto.getRandomValues(new Uint8Array(65536)); window.more = [];"
    fills_file = "for (let i = 0; i < 1000; ++i) more.push(much.slice());"
    pages = {
        "/page": {"more": uses_worker('new SharedWorker("/worker.js").port'), "types_text": False},
        "/other": {
            "more": uses_worker('new SharedWorker("/worker.js").port') + has_much + fills_file,
            "types_text": False,
        },
        "/worker.js": {"contents": ends_once_it_may, "content_type": "text/javascript"},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        server.report("/page", "loaded")
        server.requests_to_act.get(timeout=TIMEOUT)
        server.run("open", "/other")
        before = server.report("/other", "loaded")
        server.run("show", "/page#pushed")
        server.run("start_to_unload", "/other#pushed")
        wait_until(lambda: any(file.stat().st_size for file in browser.files()), "the page is written", interval=0.001)
        with browser.stopped_browser_process():
            server.permissions_to_act.put(None)
            # The worker ends before the browser hears that the page is saved.
            time.sleep(0.5)
        time.sleep(0.5)
        server.lives_that_reported()
        server.run("show", "/other#pushed")
        assert server.wait_for_report("/other", "shown")["life"] == before["life"]


def test_page_whose_shared_worker_ended_meanwhile_is_loaded_again(binary):
    ends_worker = {"more": 'new SharedWorker("/worker.js").port.postMessage("close");', "types_text": False}
    with pages_that_share_a_worker(binary) as (browser, server, before):
        server.add_page("/ends-worker", **ends_worker)
        assert server.run("unload", "/page#pushed") is True
        server.run("open", "/ends-worker")
        server.report("/ends-worker", "loaded")
        wait_until(lambda: browser.files() == [], "the page is gone")
        server.run("show", "/page#pushed")
        after = server.report("/page", "counted")
        assert after["turn"] == 1, after
        assert after["worker_life"] != before["/page"]["worker_life"], after


def test_new_page_gets_another_worker_if_the_file_of_the_worker_is_damaged(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        damage(unload_pages_and_wait_for_worker(browser, server, "/page", "/other"))
        server.add_page("/new", **COUNTS_WITH_SHARED_WORKER)
        server.run("open", "/new")
        new_life = server.report("/new", "counted")["worker_life"]
        assert new_life != before["/page"]["worker_life"]
        for path in before:
            server.run("show", f"{path}#pushed")
            after = server.report(path, "counted")
            assert after["turn"] == 1, after
            assert after["worker_life"] == new_life, after


def uses_worker(worker):
    return f"""
        window.port = {worker};
        await new Promise(resolve => {{ port.onmessage = resolve; }});
    """


def worker_that_answers_after(steps):
    contents = f"""
        const run = async port => {{
            {steps}
            port.postMessage("ready");
        }};
        if (self.DedicatedWorkerGlobalScope)
            run(self);
        self.onconnect = ({{ ports }}) => run(ports[0]);
    """
    return {"contents": contents, "content_type": "text/javascript"}


def test_page_whose_worker_would_have_heard_of_others_is_loaded_again(binary):
    holds_database_and_channel = """
        self.channel = new BroadcastChannel("news");
        self.database = await new Promise(resolve => {
            const request = indexedDB.open("database");
            request.onupgradeneeded = () => request.result.createObjectStore("store");
            request.onsuccess = () => resolve(request.result);
        });
    """
    opens_database = """await new Promise(resolve => {{
        const request = indexedDB.open("database", {version});
        request.onsuccess = () => {{
            request.result.transaction("store", "readwrite").objectStore("store").put(1, 1).onsuccess = resolve;
        }};
    }});"""
    # The browser process has heard of a message once it has answered.
    steps_of_others = {
        'new BroadcastChannel("other news").postMessage(1); await cookieStore.getAll();': True,
        'new BroadcastChannel("news").postMessage(1); await cookieStore.getAll();': False,
        opens_database.format(version=1): True,
        opens_database.format(version=2): False,
    }
    dedicated_worker = 'new Worker("/worker.js")'
    shared_worker = 'new SharedWorker("/worker.js").port'
    for worker, is_another_run, user_typed in itertools.product(
        (dedicated_worker, shared_worker), (False, True), (False, True)
    ):
        for steps, leaves_worker_alone in steps_of_others.items():
            goes_on = leaves_worker_alone or user_typed
            pages = {
                "/page": {"more": uses_worker(worker) + (USER_TYPED["more"] if user_typed else "")},
                "/worker.js": worker_that_answers_after(holds_database_and_channel),
                "/other": {"more": steps, "types_text": False},
            }
            with running_browser(binary, "/page", pages=pages) as (browser, server):
                before = server.report("/page", "loaded")
                if worker is shared_worker:
                    unload_pages_and_wait_for_worker(browser, server, "/page")
                else:
                    assert server.run("unload", "/page#pushed") is True
                    assert len(browser.files()) == 1
                if is_another_run:
                    browser.stop()
                    browser.start()
                server.run("open", "/other")
                server.wait_for_report("/other", "loaded")
                # The next run does not list the tab of the page before the user selects it, so it has to be the last one.
                server.run("close", "about:blank")
                server.run("close", "/other#pushed")
                after = server.wait_for_report("/page", "shown" if goes_on else "loaded")
                assert (after["life"] == before["life"]) is goes_on, (worker, is_another_run, user_typed, steps)


def test_page_whose_worker_has_what_no_file_has_is_not_saved(binary):
    for steps in (
        'await new Promise(resolve => navigator.locks.request("lock", () => new Promise(resolve)));',
        'URL.createObjectURL(new Blob(["text"]));',
        "navigator.serviceWorker.onmessage = () => {};",
    ):
        pages = {
            "/page": {"more": uses_worker('new Worker("/worker.js")')},
            "/worker.js": worker_that_answers_after(steps),
        }
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            server.report("/page", "loaded")
            assert server.run("unload", "/page#pushed") is True
            assert browser.files() == [], steps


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


def opens_database(steps):
    more = f"""
        const open_database = version => new Promise(resolve => {{
            const request = indexedDB.open("database", version);
            request.onupgradeneeded = () => request.result.createObjectStore(`store of version ${{version}}`);
            request.onsuccess = () => resolve(request.result);
        }});
        ({steps}).then(() => tell("done"));
        return;
    """
    return {"more": more, "types_text": False}


HOLDS_DATABASE_AND_CHANNEL = """
    window.channel = new BroadcastChannel("news");
    channel.onmessage = () => {};
    await new Promise(resolve => {
        const request = indexedDB.open("database");
        request.onupgradeneeded = () => request.result.createObjectStore("store of version 1");
        request.onsuccess = () => {
            window.database = request.result;
            resolve();
        };
    });
"""
WRITES_TO_DATABASE = """
    database.transaction("store of version 1", "readwrite")
        .objectStore("store of version 1").put(Math.random(), "number");
"""


def damage(path):
    contents = bytearray(path.read_bytes())
    contents[len(contents) // 2] ^= 1
    path.write_bytes(contents)


def test_page_that_cannot_come_back_is_loaded_again(binary):
    def damage_page(browser, server):
        damage(*browser.files())

    def remove_page(browser, server):
        browser.files()[0].unlink()

    def upgrade_database(browser, server):
        server.run("open", "/upgrades-database")
        server.report("/upgrades-database", "done")

    def make_database_again(browser, server):
        server.run("open", "/makes-database-again")
        server.report("/makes-database-again", "done")

    def send_too_much(browser, server):
        server.run("open", "/sends-too-much")
        server.report("/sends-too-much", "done")

    pages = {
        "/page": {"more": HOLDS_DATABASE_AND_CHANNEL},
        "/upgrades-database": opens_database("open_database(2)"),
        "/makes-database-again": opens_database("""
            new Promise(resolve => indexedDB.deleteDatabase("database").onsuccess = resolve).then(() => open_database(1))
        """),
        "/sends-too-much": {
            "more": """
                const channel = new BroadcastChannel("news");
                for (let i = 0; i < 20; ++i)
                    channel.postMessage("x".repeat(1024 * 1024));
                tell("done");
                return;
            """,
            "types_text": False,
        },
    }
    for change in (damage_page, remove_page, upgrade_database, make_database_again, send_too_much):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = server.report("/page", "loaded")
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == 1
            (page,) = browser.files()
            server.requests_for_pages()
            change(browser, server)
            server.run("show", "/page#pushed")
            after = server.report("/page", "loaded")
            assert (after["turn"], after["counter"]) == (1, 2), (change.__name__, before, after)
            assert server.requests_for_pages().count("/page") == 1, change.__name__
            assert page not in browser.files(), change.__name__
            if change is damage_page:
                browser.wait_until_renderer_of_failed_load_ended()


# Two pages hear of the same things: one that is in a file meanwhile, and one that is only frozen.
HEARS_OF_OTHERS = """
    const log = [];
    const note = (...what) => log.push(what.join(" "));
    const send = report => new Image().src = `/report?${encodeURIComponent(JSON.stringify({ life, path: location.pathname, ...report }))}`;
    localStorage.setItem("read before", "as it was");
    addEventListener("storage", event => note("storage", event.key, event.oldValue, event.newValue, event.url));
    cookieStore.addEventListener("change", ({ changed, deleted }) => {
        note("cookies", ...changed.map(({ name, value }) => `${name}=${value}`), "-", ...deleted.map(({ name }) => name));
    });
    const channel = new BroadcastChannel("news");
    channel.onmessage = ({ data }) => note("message", data instanceof Uint8Array ? `bytes ${data}` : JSON.stringify(data));
    new BroadcastChannel("silent").onmessage = () => note("a message that nobody sent");
    let is_to_tell = false;
    document.addEventListener("resume", () => {
        // A hidden page may get no time on a busy machine until it is saved, and goes on twice in a row then.
        if (is_to_tell)
            return;
        is_to_tell = true;
        note("resume");
        setTimeout(() => {
            is_to_tell = false;
            note("then", localStorage.getItem("typed"), localStorage.getItem("signal"), document.cookie);
            send({ why: "heard", log: log.splice(0) });
        }, 300);
    });
"""
FREEZES_ITSELF = """
    new BroadcastChannel("control").onmessage = () => {
        send({ why: "freezes" });
        setTimeout(() => internals.freezePage(3000), 100);
    };
"""
TELLS_OTHERS = """
    new BroadcastChannel("control").postMessage("freeze");
    await new Promise(resolve => setTimeout(resolve, 1000));
    const channel = new BroadcastChannel("news");
    for (let i = 0; i < 10; ++i)
        localStorage.setItem("typed", `text ${i}`);
    channel.postMessage({ text: "cloned", list: [1, 2] });
    localStorage.setItem("signal", "now");
    channel.postMessage(new Uint8Array([1, 2, 3]));
    localStorage.removeItem("signal");
    await cookieStore.set("flavor", "oat");
    await cookieStore.delete("flavor");
    channel.postMessage("the last one");
    localStorage.setItem("typed", "the last text");
    // The browser process has heard of all once it has answered.
    await cookieStore.getAll();
    tell("told");
    return;
"""


def next_report(server, path, why):
    # The pages also tell that they are shown.
    while (report := server.reports.get(timeout=TIMEOUT))["why"] in ("shown", "resumed"):
        pass
    assert (report["path"], report["why"]) == (path, why), report
    return report


def what_teller_did(server):
    writer = f"http://127.0.0.1:{server.server_port}/teller#pushed"
    texts = ["", *(f"text {number}" for number in range(10)), "the last text"]
    return [
        "resume",
        *(f"storage typed {old} {new} {writer}" for old, new in zip(texts, texts[1:])),
        f"storage signal  now {writer}",
        f"storage signal now  {writer}",
        'message {"text":"cloned","list":[1,2]}',
        "message bytes 1,2,3",
        'message "the last one"',
        "cookies flavor=oat -",
        "cookies - flavor",
        "then the last text  ",
    ]


def test_page_hears_of_what_others_did_while_it_was_away(binary):
    pages = {
        "/page": {"more": HEARS_OF_OTHERS},
        "/frozen": {"more": HEARS_OF_OTHERS + FREEZES_ITSELF},
        "/teller": {"more": TELLS_OTHERS, "types_text": False},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("open", "/frozen")
        server.report("/frozen", "loaded")
        assert server.run("unload", "/page#pushed") is True
        (page,) = browser.files()
        server.run("open", "/teller")
        next_report(server, "/frozen", "freezes")
        next_report(server, "/teller", "told")
        log_of_frozen_page = next_report(server, "/frozen", "heard")["log"]
        assert page in browser.files()
        assert page.with_suffix(".record") not in browser.files("record"), "a later run would not know what was missed"

        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "heard")
        assert after["life"] == before["life"], after
        assert sorted(after["log"]) == sorted(what_teller_did(server)), after["log"]
        assert after["log"] == log_of_frozen_page, (after["log"], log_of_frozen_page)
        assert server.requests_for_pages() == ["/page", "/frozen", "/teller"]


HAS_FRAME_OF_ANOTHER_ORIGIN = """
    const frame = document.createElement("iframe");
    frame.src = `http://other.site.localhost:${location.port}/frame`;
    document.body.append(frame);
    return;
"""


def test_frame_of_another_origin_hears_of_what_others_did_while_it_was_away(binary):
    frame = """<!doctype html>
        <script>
            const life = Math.random();
            const heard = [];
            const tell = why => {
                const report = { life, path: "/frame", why, heard };
                new Image().src = `/report?${encodeURIComponent(JSON.stringify(report))}`;
            };
            addEventListener("storage", ({ key, newValue }) => heard.push(`${key} is ${newValue}`));
            const channel = new BroadcastChannel("news");
            channel.onmessage = ({ data }) => heard.push(data);
            document.addEventListener("resume", () => setTimeout(() => tell("heard"), 300));
            onload = () => tell("loaded");
        </script>
    """
    tells_others = """
        localStorage.setItem("key", `from ${location.hostname}`);
        new BroadcastChannel("news").postMessage(`hello from ${location.hostname}`);
        // The browser process has heard of all once it has answered.
        await cookieStore.getAll();
        tell("told");
        return;
    """
    pages = {
        "/page": {"more": HAS_FRAME_OF_ANOTHER_ORIGIN},
        "/frame": {"contents": frame},
        "/teller": {"more": tells_others, "types_text": False},
    }
    with running_browser(binary, pages=pages) as (browser, server):
        page = f"http://app.site.localhost:{server.server_port}/page"
        browser.start(page)
        before = server.report("/frame", "loaded")
        assert server.run("unload", f"{page}#pushed") is True
        assert len(browser.files()) == 1
        assert browser.files("record") == [], "a later run could not tell whether the storage of the frame has changed"
        for host in ("app", "other"):
            server.run("open", f"http://{host}.site.localhost:{server.server_port}/teller")
            server.report("/teller", "told")
        server.run("show", f"{page}#pushed")
        after = server.wait_for_report("/frame", "heard")
        assert after["life"] == before["life"], after
        assert sorted(after["heard"]) == ["hello from other.site.localhost", "key is from other.site.localhost"], after
        assert server.requests_for_pages() == ["/page", "/frame", "/teller", "/teller"]


def test_documents_that_a_frame_of_another_origin_made_keep_its_origin(binary):
    frame = """<!doctype html>
        <script>
            const life = Math.random();
            const html = "<p>a paragraph</p>";
            const documents = {
                createHTMLDocument: document.implementation.createHTMLDocument("a title"),
                parseFromString: new DOMParser().parseFromString(html, "text/html"),
                parseHTML: Document.parseHTML(html),
                parseHTMLUnsafe: Document.parseHTMLUnsafe(html),
            };
            const tell = why => {
                const domains = Object.entries(documents).map(([maker, { domain }]) => [maker, domain]);
                const report = { life, path: "/frame", why, domains: Object.fromEntries(domains) };
                new Image().src = `/report?${encodeURIComponent(JSON.stringify(report))}`;
            };
            document.addEventListener("resume", () => tell("resumed"));
            onload = () => tell("loaded");
        </script>
    """
    makers = ["createHTMLDocument", "parseFromString", "parseHTML", "parseHTMLUnsafe"]
    pages = {"/page": {"more": HAS_FRAME_OF_ANOTHER_ORIGIN}, "/frame": {"contents": frame}}
    with running_browser(binary, pages=pages) as (browser, server):
        page = f"http://app.site.localhost:{server.server_port}/page"
        browser.start(page)
        before = server.report("/frame", "loaded")
        assert before["domains"] == dict.fromkeys(makers, "other.site.localhost"), before
        assert server.run("unload", f"{page}#pushed") is True
        assert len(browser.files()) == 1
        server.run("show", f"{page}#pushed")
        after = server.wait_for_report("/frame", "resumed")
        assert after["life"] == before["life"], after
        assert after["domains"] == before["domains"], (before, after)


def test_page_that_changed_a_function_of_another_origin_is_not_saved(binary):
    changes = (
        ("", True),
        ("post.extra = 1;", False),
        ("delete post.name;", False),
        ('Object.defineProperty(post, "length", { value: 5 });', False),
        ('Object.defineProperty(post, "name", { enumerable: true });', False),
    )
    for change, is_saved in changes:
        changes_function = f"""
            const frame = document.createElement("iframe");
            frame.src = `http://other.site.localhost:${{location.port}}/frame`;
            await new Promise(resolve => {{
                frame.onload = resolve;
                document.body.append(frame);
            }});
            const post = frame.contentWindow.postMessage;
            {change}
            new Image().src = "/report?" + encodeURIComponent(JSON.stringify({{ path: "/page", why: "changed" }}));
            return;
        """
        pages = {
            "/page": {"more": changes_function, "types_text": False},
            "/frame": {"contents": "<!doctype html>"},
        }
        with running_browser(binary, pages=pages) as (browser, server):
            page = f"http://app.site.localhost:{server.server_port}/page"
            browser.start(page)
            server.report("/page", "changed")
            assert server.run("unload", f"{page}#pushed") is True
            assert len(browser.files()) == is_saved, change
            refusal = "a function of a window of another origin that script changed"
            assert (refusal in browser.log.read_text(errors="replace")) is not is_saved, change


def test_page_whose_sandboxed_frame_has_no_url_is_not_saved(binary):
    has_sandboxed_frame = """
        const frame = document.createElement("iframe");
        frame.sandbox = "allow-scripts";
        frame.srcdoc = `
            <script>
                const { domain } = document.implementation.createHTMLDocument("a title");
                const report = { path: "/frame", why: "loaded", domain };
                new Image().src = "/report?" + encodeURIComponent(JSON.stringify(report));
            <\\/script>
        `;
        document.body.append(frame);
        return;
    """
    with running_browser(binary, "/page", pages={"/page": {"more": has_sandboxed_frame}}) as (browser, server):
        assert server.report("/frame", "loaded")["domain"] == ""
        assert server.run("unload", "/page#pushed") is True
        assert browser.files() == []
        refusal = "a frame of another process whose document cannot be loaded again by its URL"
        assert refusal in browser.log.read_text(errors="replace")
        server.run("show", "/page#pushed")
        assert server.report("/frame", "loaded")["domain"] == ""


def test_worker_of_an_opaque_origin_hears_nothing_from_other_origins(binary):
    # Each worker of a data: URL has an origin of its own.
    worker = """
        const channel = new BroadcastChannel("news");
        channel.onmessage = ({ data }) => postMessage(`heard ${data}`);
        onmessage = ({ data }) => {
            channel.postMessage(data);
            postMessage("posted");
        };
    """
    page = f"""
        const worker = new Worker("data:text/javascript," + encodeURIComponent({json.dumps(worker)}));
        worker.onmessage = ({{ data }}) => tell(data);
        worker.postMessage(`text of ${{location.pathname}}`);
        return;
    """
    pages = {"/page": {"more": page}, "/other": {"more": page, "types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "posted")
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files()) == 1
        server.run("open", "/other")
        server.report("/other", "posted")
        server.run("show", "/page#pushed")
        assert server.report("/page", "shown")["life"] == before["life"]


# In seconds, from termination_delay() in ServiceWorkerRegistry.cpp.
TIME_UNTIL_SERVICE_WORKER_STOPS = 10
TIME_AWAKE_IN_BACKGROUND = 10
# Waits for the server before it answers, and then tells all of its clients too.
SERVICE_WORKER = """
    const version = VERSION;
    const run = String(Math.random());
    const send = report => fetch(`/report?${encodeURIComponent(JSON.stringify({ path: "/worker.js", ...report }))}`);
    oninstall = () => skipWaiting();
    onactivate = event => event.waitUntil(clients.claim());
    onfetch = event => {
        if (new URL(event.request.url).pathname === "/version")
            event.respondWith(new Response(`version ${version}`));
        if (new URL(event.request.url).pathname === "/run")
            event.respondWith(new Response(run));
    };
    onmessage = event => event.waitUntil((async () => {
        await fetch("/held");
        event.source.postMessage(`answer to ${event.data}`);
        const windows = await clients.matchAll();
        for (const client of windows)
            client.postMessage({ url: new URL(client.url).pathname, state: client.visibilityState });
        // The browser process has heard of all once it has answered.
        const client = await clients.get(event.source.id);
        await send({ why: "answered", clients: windows.length, finds_page: client?.id === event.source.id });
    })());
"""


def service_worker(version, more=""):
    return {"contents": SERVICE_WORKER.replace("VERSION", str(version)) + more, "content_type": "text/javascript"}


USES_SERVICE_WORKER = """
    const { serviceWorker } = navigator;
    let messages = 0;
    serviceWorker.onmessage = ({ data, source }) => {
        heard.push(`${JSON.stringify(data)} from ${source === serviceWorker.controller ? "the controller" : "another"}`);
        // Two reports at once can overtake each other.
        if (++messages % 2 === 0)
            tell("messages");
    };
    const registration = await serviceWorker.register("/worker.js");
    if (!serviceWorker.controller)
        await new Promise(resolve => serviceWorker.addEventListener("controllerchange", resolve, { once: true }));
    const version_of_worker = async () => (await fetch("/version")).text();
    heard.push(await version_of_worker());
    serviceWorker.addEventListener("controllerchange", async () => {
        heard.push("another controller", await version_of_worker());
        tell("controllerchange");
    });
"""
ASKS_SERVICE_WORKER = USES_SERVICE_WORKER + 'serviceWorker.controller.postMessage("a question");'


def report_after_others(server, why, path="/page"):
    """The report of the page with what it heard before the others, too."""
    heard = []
    while True:
        report = server.reports.get(timeout=TIMEOUT)
        if report["path"] == path:
            heard += report["heard"]
            if report["why"] == why:
                return report | {"heard": heard}


def numbers_of_clients_in_answers(server, number_of_answers):
    """Waits for the answers of the service worker. What pages report before the last of them stays there to be read."""
    answers = []
    others = []
    while len(answers) < number_of_answers:
        report = server.reports.get(timeout=TIMEOUT)
        is_answer = (report["path"], report["why"]) == ("/worker.js", "answered")
        (answers if is_answer else others).append(report)
    for report in others:
        server.reports.put(report)
    return [answer["clients"] for answer in answers]


@contextlib.contextmanager
def browser_with_service_worker(binary, more, more_of_worker=""):
    pages = {"/page": {"more": more}, "/worker.js": service_worker(1, more_of_worker), "/held": {}}
    with running_browser(binary, pages=pages) as (browser, server):
        answer_may_come = server.held_paths["/held"] = threading.Event()
        browser.start("/page")
        before = report_after_others(server, "loaded")
        assert before["heard"][0] == "version 1", before
        yield browser, server, before, answer_may_come


def pin_unloaded_page(browser, server):
    # The next run opens a pinned tab without being asked to.
    server.run("pin", "/page#pushed")
    browser.wait_for_session("/page#pushed", "pinned")


def close_tabs_beside_unopened_page(server, *paths):
    # A tab that nobody has selected since the browser started has no page yet, and extensions do not know it. The browser
    # selects it once those that were opened after it are closed. Unloading the page had opened the first of them.
    for path in (*paths, "about:blank"):
        server.run("close", path)


def check_that_page_gets_answers(server, before):
    after = report_after_others(server, "messages")
    assert after["life"] == before["life"], after
    messages = [line for line in after["heard"] if line.endswith("from the controller")]
    assert messages == [
        '"answer to a question" from the controller',
        '{"url":"/page","state":"hidden"} from the controller',
    ], messages


def test_page_gets_the_answer_of_its_service_worker(binary):
    with browser_with_service_worker(binary, ASKS_SERVICE_WORKER) as (browser, server, before, answer_may_come):
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files()) == 1
        assert browser.files("record") == [], "a later run would not know whether the answer has come"
        answer_may_come.set()
        answered = server.report("/worker.js", "answered")
        assert (answered["clients"], answered["finds_page"]) == (1, True), answered
        server.run("show", "/page#pushed")
        check_that_page_gets_answers(server, before)


def test_page_gets_the_answer_of_its_service_worker_in_the_next_run(binary):
    with browser_with_service_worker(binary, ASKS_SERVICE_WORKER) as (browser, server, before, answer_may_come):
        assert server.run("unload", "/page#pushed") is True
        pin_unloaded_page(browser, server)
        answer_may_come.set()
        server.report("/worker.js", "answered")
        wait_until(lambda: len(browser.files("record")) == 1, "a later run may have the page")
        browser.stop()
        browser.start()
        server.run("show", "/page#pushed")
        check_that_page_gets_answers(server, before)


def test_page_whose_service_worker_did_not_answer_is_loaded_again_by_the_next_run(binary):
    with browser_with_service_worker(binary, ASKS_SERVICE_WORKER) as (browser, server, before, answer_may_come):
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files()) == 1
        pin_unloaded_page(browser, server)
        browser.stop()
        answer_may_come.set()
        browser.start()
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "loaded")["life"] != before["life"]


def test_page_goes_on_with_its_service_worker(binary):
    with browser_with_service_worker(binary, USES_SERVICE_WORKER) as (browser, server, before, _):
        for end in (None, browser.stop, browser.kill):
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files("record")) == 1
            pin_unloaded_page(browser, server)
            if end:
                end()
                browser.start()
            server.run("pin", "/page#pushed", pinned=False)
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "shown")
            assert after["life"] == before["life"], after
            assert not any("controller" in line for line in after["heard"]), after
        assert server.requests_for_pages().count("/page") == 1


def test_service_worker_of_a_page_that_is_away_stops(binary):
    tells_run = """
        const tell_run = async () => {
            heard.push(await (await fetch("/run")).text());
            tell("run");
        };
        document.addEventListener("visibilitychange", () => document.hidden || tell_run());
        await tell_run();
    """
    with browser_with_service_worker(binary, USES_SERVICE_WORKER + tells_run) as (browser, server, before, _):
        run = before["heard"][-1]
        for time_away, is_same_run in ((0, True), (TIME_UNTIL_SERVICE_WORKER_STOPS * 1.5, False)):
            assert server.run("unload", "/page#pushed") is True
            time.sleep(time_away)
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "run")
            assert after["life"] == before["life"], after
            assert (after["heard"][-1] == run) is is_same_run, after


def test_page_hears_of_the_service_worker_that_took_over_while_it_was_away(binary):
    updates = {"more": "await (await navigator.serviceWorker.ready).update();", "types_text": False}
    with browser_with_service_worker(binary, USES_SERVICE_WORKER) as (browser, server, before, _):
        server.add_page("/updates", **updates)
        assert server.run("unload", "/page#pushed") is True
        server.add_page("/worker.js", types_text=False, **service_worker(2))
        server.run("open", "/updates")
        server.report("/updates", "loaded")
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "controllerchange")
        assert after["life"] == before["life"], after
        assert after["heard"][-2:] == ["another controller", "version 2"], after


# The page sends its answers and that it is loaded at once, so either can be the first to arrive.
def first_answers_of_loaded_page(server, path):
    reports = {}
    while not {"answers", "loaded"} <= reports.keys():
        report = server.reports.get(timeout=TIMEOUT)
        if report["path"] == path:
            reports[report["why"].partition(" ")[0]] = report
    return reports["answers"]


# A frame or worker has the service worker of its own URL then, whatever the page has. One of about:blank has none, and one of
# a blob URL that of the page.
def test_all_of_a_page_hears_of_the_service_worker_that_took_over_while_it_was_away(binary):
    asks_who_answers = """
        await until_it_is_shown();
        const address = new URL("/who", location).href;
        const questions = { page: async () => (await fetch(address)).text() };
        const add_frame = async (name, url) => {
            const frame = document.createElement("iframe");
            const frame_is_loaded = new Promise(resolve => frame.onload = resolve);
            frame.src = url;
            document.body.append(frame);
            await frame_is_loaded;
            questions[name] = async () => (await frame.contentWindow.fetch(address)).text();
        };
        const add_worker = (name, port) => {
            questions[name] = () => new Promise(resolve => {
                port.onmessage = ({ data }) => resolve(data);
                port.postMessage(address);
            });
        };
        const news = [];
        const ask_all = async () => {
            const answers = [];
            for (const [name, ask] of Object.entries(questions))
                answers.push(`${name}: ${await ask()}`);
            tell(`answers ${JSON.stringify([...news, ...answers])}`);
        };
        const service_workers = navigator.serviceWorker;
        service_workers.addEventListener("controllerchange", () => news.push("controllerchange"));
        service_workers.addEventListener("message", ({ data, source }) => news.push(`${data} from ${source === service_workers.controller ? "the controller" : "another"}`));
        service_workers.startMessages();
        document.addEventListener("visibilitychange", () => document.hidden || ask_all());
    """
    in_scope = """
        await add_frame("frame in scope", "/app/frame");
        await add_frame("other frame", "/frame");
        await add_frame("blank frame", "about:blank");
        add_worker("worker in scope", new Worker("/app/worker.js"));
        add_worker("other worker", new Worker("/worker.js"));
        const source = await (await fetch("/worker.js")).text();
        add_worker("worker of a blob", new Worker(URL.createObjectURL(new Blob([source]))));
        await ask_all();
    """
    not_in_scope = """
        await add_frame("frame in scope", "/app/frame");
        add_worker("worker in scope", new Worker("/app/worker.js"));
        add_worker("shared worker in scope", new SharedWorker("/app/shared.js").port);
        await ask_all();
    """
    claims_clients = """
        const { installing } = await navigator.serviceWorker.register("/app/claims.js");
        while (installing.state !== "activated")
            await new Promise(resolve => setTimeout(resolve, 10));
    """
    service_worker_that_claims = """
        onfetch = event => {
            if (event.request.url.endsWith("/who"))
                event.respondWith(new Response("the service worker"));
        };
        const claim = async () => {
            await clients.claim();
            for (const client of await clients.matchAll())
                client.postMessage("a message");
        };
        onactivate = event => event.waitUntil(claim());
    """
    answers = "answer = async address => (await fetch(address)).text();"
    javascript = {"content_type": "text/javascript"}
    pages = {
        "/other": {"more": claims_clients, "types_text": False},
        "/who": {"contents": "the network"},
        "/app/claims.js": {"contents": service_worker_that_claims, **javascript},
        **{path: {"contents": "<!doctype html><p>a frame</p>"} for path in ("/frame", "/app/frame")},
        **{
            path: {
                "contents": f"{answers} onmessage = async ({{ data }}) => postMessage(await answer(data));",
                **javascript,
            }
            for path in ("/worker.js", "/app/worker.js")
        },
        "/app/shared.js": {
            "contents": f"{answers} onconnect = ({{ ports: [port] }}) => port.onmessage = async ({{ data }}) => port.postMessage(await answer(data));",
            **javascript,
        },
    }
    cases = {
        "/app/page": (in_scope, ["page", "frame in scope", "worker in scope", "worker of a blob"]),
        "/page": (not_in_scope, ["frame in scope", "worker in scope", "shared worker in scope"]),
    }
    for (path, (adds_others, taken)), where in itertools.product(
        cases.items(), ("hidden", "file", "file of the last run")
    ):
        page = {"more": asks_who_answers + adds_others}
        with running_browser(binary, path, pages={path: page, **pages}) as (browser, server):
            before = first_answers_of_loaded_page(server, path)
            answers_before = json.loads(before["why"].removeprefix("answers "))
            questions = [answer.removesuffix(": the network") for answer in answers_before]
            assert set(taken) < set(questions), before
            if where != "hidden":
                assert server.run("unload", f"{path}#pushed") is True
                if "shared worker in scope" in taken:
                    wait_until(lambda: len(browser.files("worker")) == 1, "the shared worker is in a file as well")
            if where == "file of the last run":
                wait_until(lambda: len(browser.files("record")) == 1, "a later run may have the page")
                browser.stop()
                browser.start()
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            if where == "file of the last run":
                close_tabs_beside_unopened_page(server, "/other#pushed")
            else:
                server.run("show", f"{path}#pushed")
            after = server.wait_for_report_that_starts_with(path, "answers ")
            assert (after["life"], after["text"]) == (before["life"], "typed by the user"), (path, where, after)
            news = ["controllerchange", "a message from the controller"] if "page" in taken else []
            answers_now = [
                f"{question}: {'the service worker' if question in taken else 'the network'}" for question in questions
            ]
            assert json.loads(after["why"].removeprefix("answers ")) == news + answers_now, (path, where, after)


def test_frames_keep_their_service_worker_as_another_one_takes_over_the_page_while_it_is_away(binary):
    page = """
        await until_it_is_shown();
        const address = new URL("/who", location).href;
        const frame = document.createElement("iframe");
        const frame_is_loaded = new Promise(resolve => frame.onload = resolve);
        frame.src = "/app/frame";
        document.body.append(frame);
        await frame_is_loaded;
        let changes = 0;
        navigator.serviceWorker.addEventListener("controllerchange", () => ++changes);
        const ask = async () => {
            const answers = [];
            for (const { fetch } of [window, frame.contentWindow])
                answers.push(await (await fetch(address)).text());
            tell(`answers ${JSON.stringify([...answers, changes])}`);
        };
        document.addEventListener("visibilitychange", () => document.hidden || ask());
        await ask();
    """

    def service_worker_named(name, claims):
        return {
            "contents": f"""
                onfetch = event => {{
                    if (event.request.url.endsWith("/who"))
                        event.respondWith(new Response("{name}"));
                }};
                onactivate = event => event.waitUntil({"clients.claim()" if claims else "undefined"});
            """,
            "content_type": "text/javascript",
        }

    def registers(url):
        more = f"""
            const {{ installing }} = await navigator.serviceWorker.register("{url}");
            while (installing.state !== "activated")
                await new Promise(resolve => setTimeout(resolve, 10));
        """
        return {"more": more, "types_text": False}

    for claims, where in itertools.product((True, False), ("hidden", "file", "file of the last run")):
        pages = {
            "/registers-outer": registers("/app/outer.js"),
            "/registers-inner": registers("/app/page/inner.js"),
            "/app/page/": {"more": page},
            "/app/frame": {"contents": "<!doctype html><p>a frame</p>"},
            "/app/outer.js": service_worker_named("outer", True),
            "/app/page/inner.js": service_worker_named("inner", claims),
        }
        with running_browser(binary, "/registers-outer", pages=pages) as (browser, server):
            server.wait_for_report("/registers-outer", "loaded")
            server.run("open", "/app/page/")
            before = first_answers_of_loaded_page(server, "/app/page/")
            assert before["why"] == 'answers ["outer","outer",0]', before
            if where != "hidden":
                assert server.run("unload", "/app/page/#pushed") is True
            if where == "file of the last run":
                wait_until(lambda: len(browser.files("record")) == 1, "a later run may have the page")
                server.run("close", "/registers-outer#pushed")
                browser.stop()
                browser.start()
            server.run("open", "/registers-inner")
            server.wait_for_report("/registers-inner", "loaded")
            if where == "file of the last run":
                close_tabs_beside_unopened_page(server, "/registers-inner#pushed")
            else:
                server.run("show", "/app/page/#pushed")
            after = server.wait_for_report_that_starts_with("/app/page/", "answers ")
            assert after["life"] == before["life"], (claims, where, after)
            answers = ["inner", "outer", 1] if claims else ["outer", "outer", 0]
            assert json.loads(after["why"].removeprefix("answers ")) == answers, (claims, where, after)


def test_page_goes_on_after_its_service_worker_answered_at_once(binary):
    answers_at_once = 'onmessage = ({ source }) => source.postMessage("an answer");'
    asks_twice = (
        USES_SERVICE_WORKER
        + """
        for (let time = 0; time < 2; ++time) {
            const answer = new Promise(resolve => serviceWorker.addEventListener("message", resolve, { once: true }));
            serviceWorker.controller.postMessage("a question");
            await answer;
        }
    """
    )
    with browser_with_service_worker(binary, asks_twice, answers_at_once) as (browser, server, before, _):
        for end in (browser.stop, browser.kill):
            assert server.run("unload", "/page#pushed") is True
            wait_until(lambda: len(browser.files("record")) == 1, "a later run may have the page")
            pin_unloaded_page(browser, server)
            end()
            browser.start()
            server.run("pin", "/page#pushed", pinned=False)
            server.run("show", "/page#pushed")
            assert server.wait_for_report("/page", "shown")["life"] == before["life"]


def test_later_run_has_the_page_once_its_service_worker_ended(binary):
    with browser_with_service_worker(binary, ASKS_SERVICE_WORKER) as (browser, server, before, _):
        assert server.run("unload", "/page#pushed") is True
        assert browser.files("record") == []
        for process in browser.renderers():
            # That of the page ends by itself, as its tab is unloaded.
            with contextlib.suppress(ProcessLookupError):
                os.kill(process, signal.SIGKILL)
        browser.wait_for_record()


def test_page_gets_an_answer_that_comes_while_it_is_saved(binary):
    asks = MANY_OBJECTS + ASKS_SERVICE_WORKER
    with browser_with_service_worker(binary, asks) as (browser, server, before, answer_may_come):
        unload_and_act_meanwhile(browser, server, answer_may_come.set)
        server.wait_for_report("/worker.js", "answered")
        browser.wait_for_record()
        pin_unloaded_page(browser, server)
        browser.kill()
        browser.start()
        server.run("show", "/page#pushed")
        check_that_page_gets_answers(server, before)


def test_page_that_is_on_its_way_back_gets_no_record(binary):
    asks_before_it_is_saved = """
        document.addEventListener("visibilitychange", () => {
            if (document.hidden)
                serviceWorker.controller.postMessage("a question");
        });
    """
    asks = TAKES_LONG_TO_LOAD + USES_SERVICE_WORKER + asks_before_it_is_saved
    with browser_with_service_worker(binary, asks) as (browser, server, _, answer_may_come):
        for delay_in_milliseconds in range(0, 200, 10):
            assert server.run("unload", "/page#pushed") is True
            assert browser.files("record") == []
            server.run("show", "/page#pushed")
            time.sleep(delay_in_milliseconds / 1000)
            answer_may_come.set()
            # If the browser ends now, the page may be why, and no later run tries it again.
            awaited = {("/worker.js", "answered"), ("/page", "shown")}
            deadline = time.monotonic() + TIMEOUT
            while awaited:
                assert browser.files("record") == [], f"after {delay_in_milliseconds} ms"
                assert time.monotonic() < deadline, awaited
                with contextlib.suppress(queue.Empty):
                    report = server.reports.get(timeout=0.005)
                    awaited.discard((report["path"], report["why"]))
            answer_may_come.clear()


def test_page_that_is_back_gets_no_record_of_what_it_was(binary):
    # The browser process forgets the file of a page that is back once the page gets a message.
    gives_no_answer = 'onmessage = event => event.waitUntil(fetch("/held").then(() => send({ why: "done" })));'
    with browser_with_service_worker(binary, ASKS_SERVICE_WORKER, gives_no_answer) as (browser, server, _, may_end):
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files()) == 1
        server.run("show", "/page#pushed")
        server.wait_for_report("/page", "shown")
        may_end.set()
        server.wait_for_report("/worker.js", "done")
        for _ in range(20):
            assert browser.files("record") == [], "the page has gone on since it was saved"
            time.sleep(0.05)


ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE = {
    "more": 'navigator.serviceWorker.controller.postMessage("a question");',
    "types_text": False,
}
ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE_TWICE = {
    "more": ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE["more"] * 2,
    "types_text": False,
}


def test_question_of_another_page_keeps_no_page_from_the_next_run(binary):
    for is_of_earlier_run in (False, True):
        with browser_with_service_worker(binary, USES_SERVICE_WORKER) as (browser, server, before, _):
            server.add_page("/asks", **ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE)
            assert server.run("unload", "/page#pushed") is True
            if is_of_earlier_run:
                browser.stop()
                browser.start()
            server.run("open", "/asks")
            server.wait_for_report("/asks", "loaded")
            browser.stop()
            assert len(browser.files("record")) == 1, "the page itself waits for no answer"
            browser.start()
            server.wait_for_report("/asks", "loaded")
            close_tabs_beside_unopened_page(server, "/asks#pushed")
            assert server.wait_for_report("/page", "shown")["life"] == before["life"]


def test_page_hears_what_its_service_worker_tells_it_because_of_another_page(binary):
    tells_of_message = 'serviceWorker.addEventListener("message", ({ data }) => tell(`message for ${data.url}`));'
    more = MANY_OBJECTS + USES_SERVICE_WORKER + tells_of_message
    for browser_quits in (False, True):
        with browser_with_service_worker(binary, more) as (browser, server, before, answer_may_come):
            server.add_page("/asks", **ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE)
            server.run("open", "/asks")
            server.wait_for_report("/asks", "loaded")
            unload_and_act_meanwhile(browser, server, answer_may_come.set)
            server.wait_for_report("/worker.js", "answered")
            if browser_quits:
                pin_unloaded_page(browser, server)
                browser.stop()
                browser.start()
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "message for /page")
            assert after["life"] == before["life"], after
            messages = [line for line in after["heard"] if line.endswith("from the controller")]
            assert messages == ['{"url":"/page","state":"hidden"} from the controller'], messages


def test_page_keeps_its_service_worker_after_it_changed_its_url(binary):
    leaves_scope = 'history.pushState({ number: 8 }, "", "/elsewhere");'
    pages = {
        "/app/page": {"more": USES_SERVICE_WORKER.replace("/worker.js", "/app/worker.js") + leaves_scope},
        "/app/worker.js": service_worker(1),
        "/app/asks": ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE_TWICE,
    }
    with running_browser(binary, "/app/page", pages=pages) as (browser, server):
        before = server.report("/elsewhere", "loaded")
        for end, page_is_opened_at_once in ((None, False), (browser.stop, False), (browser.stop, True)):
            assert server.run("unload", "/elsewhere") is True
            wait_until(lambda: len(browser.files("record")) == 1, "a later run may have the page")
            if page_is_opened_at_once:
                server.run("pin", "/elsewhere")
                browser.wait_for_session("/elsewhere", "pinned")
            if end:
                end()
                browser.start()
            server.run("open", "/app/asks")
            assert numbers_of_clients_in_answers(server, 2) == [2, 2]
            if not end or page_is_opened_at_once:
                server.run("show", "/elsewhere")
            close_tabs_beside_unopened_page(server, "/app/asks#pushed")
            after = report_after_others(server, "messages", "/elsewhere")
            assert after["life"] == before["life"], after
            messages = [line for line in after["heard"] if "controller" in line or "another" in line]
            assert messages == ['{"url":"/app/page","state":"hidden"} from the controller'] * 2, messages
        assert server.requests_for_pages().count("/app/page") == 1


def test_page_whose_question_crossed_a_report_of_its_service_worker_waits_for_the_answer(binary):
    # The browser process gets the question and the report that the event of the greeting is over at once, in any order.
    # It hears only a while later that the worker works on the question.
    takes_long = """
        const answer = onmessage;
        onmessage = event => {
            if (event.data === "a greeting")
                return event.waitUntil(fetch("/act?worker"));
            for (const end = Date.now() + 1500; Date.now() < end;);
            answer(event);
        };
    """
    greets_and_asks = (
        USES_SERVICE_WORKER
        + """
        const greet_and_ask = async () => {
            serviceWorker.controller.postMessage("a greeting");
            await fetch("/act");
            serviceWorker.controller.postMessage("a question");
        };
        serviceWorker.addEventListener("message", ({ data }) => {
            if (typeof data !== "string")
                return;
            tell("answer");
            greet_and_ask();
        });
        greet_and_ask();
    """
    )
    with browser_with_service_worker(binary, greets_and_asks, takes_long) as (browser, server, before, answer_may_come):
        for _ in range(4):
            asking = {server.requests_to_act.get(timeout=TIMEOUT) for _ in range(2)}
            assert asking == {"/act", "/act?worker"}, asking
            with browser.stopped_browser_process():
                for _ in range(2):
                    server.permissions_to_act.put(None)
                time.sleep(0.2)
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == 1
            assert browser.files("record") == [], "the question is not answered yet"
            answer_may_come.set()
            server.wait_for_report("/worker.js", "answered")
            answer_may_come.clear()
            server.run("show", "/page#pushed")
            assert server.wait_for_report("/page", "answer")["life"] == before["life"]


def test_page_hears_in_the_next_run_of_the_service_worker_that_took_over_before(binary):
    listens = 'navigator.serviceWorker.addEventListener("controllerchange", () => tell("controllerchange"));'
    pages = {
        "/page": {"more": listens},
        "/registers": {"more": USES_SERVICE_WORKER, "types_text": False},
        "/worker.js": service_worker(1),
    }
    for takes_over_in_next_run in (False, True):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = server.report("/page", "loaded")
            assert server.run("unload", "/page#pushed") is True
            if takes_over_in_next_run:
                browser.stop()
                browser.start()
            server.run("open", "/registers")
            server.wait_for_report("/registers", "loaded")
            if not takes_over_in_next_run:
                browser.stop()
                browser.start()
            close_tabs_beside_unopened_page(server, "/registers#pushed")
            assert server.wait_for_report("/page", "controllerchange")["life"] == before["life"]


def test_page_hears_of_what_its_service_worker_sent_in_the_next_run(binary):
    for page_is_opened_at_once in (False, True):
        with browser_with_service_worker(binary, USES_SERVICE_WORKER) as (browser, server, before, answer_may_come):
            answer_may_come.set()
            server.add_page("/asks", **ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE_TWICE)
            assert server.run("unload", "/page#pushed") is True
            if page_is_opened_at_once:
                pin_unloaded_page(browser, server)
            browser.stop()
            browser.start()
            server.run("open", "/asks")
            assert numbers_of_clients_in_answers(server, 2) == [2, 2]
            if page_is_opened_at_once:
                server.run("show", "/page#pushed")
            else:
                close_tabs_beside_unopened_page(server, "/asks#pushed")
            after = report_after_others(server, "messages")
            assert after["life"] == before["life"], after
            messages = [line for line in after["heard"] if line.endswith("from the controller")]
            assert messages == ['{"url":"/page","state":"hidden"} from the controller'] * 2, messages


def test_page_gets_what_its_service_worker_handed_over_while_it_was_away(binary):
    hands_over = """
        onmessage = event => event.waitUntil((async () => {
            const page = (await clients.matchAll()).find(({ url }) => new URL(url).pathname === "/page");
            const { port1, port2 } = new MessageChannel();
            const answer = new Promise(resolve => port1.onmessage = ({ data }) => resolve(data));
            page.postMessage({ blob: new Blob(["text of a blob"]) });
            page.postMessage({ text: "a port" }, [port2]);
            await send({ why: "handed over" });
            await send({ why: "answer", answer: await answer });
        })());
    """
    takes = """
        const texts = [];
        navigator.serviceWorker.onmessage = async ({ data: { blob, text }, ports: [port] }) => {
            texts.push(blob?.text() ?? text);
            port?.postMessage(await Promise.all(texts));
        };
    """
    with browser_with_service_worker(binary, USES_SERVICE_WORKER + takes, hands_over) as (browser, server, before, _):
        server.add_page("/asks", **ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE)
        assert server.run("unload", "/page#pushed") is True
        server.run("open", "/asks")
        server.wait_for_report("/worker.js", "handed over")
        assert len(browser.files()) == 1
        assert browser.files("record") == [], "no later run can have what a process handed over"
        server.run("show", "/page#pushed")
        answer = server.wait_for_report("/worker.js", "answer")["answer"]
        assert answer == ["text of a blob", "a port"], answer


def test_page_is_handed_something_just_before_its_snapshot(binary):
    hands_over = """
        onmessage = event => event.waitUntil((async () => {
            const page = (await clients.matchAll()).find(({ url }) => new URL(url).pathname === "/page");
            const { port1, port2 } = new MessageChannel();
            const answer = new Promise(resolve => port1.onmessage = ({ data }) => resolve(data));
            page.postMessage("a port", [port2]);
            // The browser process has heard of all once it has answered.
            await clients.matchAll();
            await send({ why: "handed over" });
            await send({ why: "answer", answer: await answer });
        })());
    """
    stands_still_until_told = """
        navigator.serviceWorker.onmessage = ({ data, ports: [port] }) => port.postMessage(`${data} for ${life}`);
        document.addEventListener("freeze", () => {
            const request = new XMLHttpRequest();
            request.open("GET", "/held-while-it-freezes", false);
            request.send();
        });
    """
    with browser_with_service_worker(binary, USES_SERVICE_WORKER + stands_still_until_told, hands_over) as (
        browser,
        server,
        before,
        _,
    ):
        asks_when_told = 'fetch("/act").then(() => navigator.serviceWorker.controller.postMessage("a question"));'
        server.add_page("/asks", more=asks_when_told, types_text=False)
        server.add_page("/held-while-it-freezes", contents="now")
        may_freeze = server.held_paths["/held-while-it-freezes"] = threading.Event()
        may_freeze.set()
        server.run("open", "/asks")
        server.wait_for_report("/asks", "loaded")
        browser.wait_for_record()
        may_freeze.clear()
        server.requests_for_pages()
        server.commands.put({"name": "unload", "path": "/page#pushed"})
        assert server.requests.get(timeout=TIMEOUT) == "/held-while-it-freezes"
        server.permissions_to_act.put(None)
        server.wait_for_report("/worker.js", "handed over")
        may_freeze.set()
        assert server.answers.get(timeout=TIMEOUT) is True
        server.run("show", "/page#pushed")
        answer = server.wait_for_report("/worker.js", "answer")["answer"]
        assert answer == f"a port for {before['life']}", answer


def test_ports_that_a_service_worker_hands_over_do_not_pile_up(binary):
    hands_over = """
        const ports = [];
        onmessage = event => event.waitUntil((async () => {
            const page = (await clients.matchAll()).find(({ url }) => new URL(url).pathname === "/page");
            for (let i = 0; i < NUMBER; ++i) {
                const { port1, port2 } = new MessageChannel();
                ports.push(port1);
                page.postMessage("a port", [port2]);
            }
            await send({ why: "handed over" });
        })());
    """
    for number, stays in ((10, True), (40, False), (200, False)):
        worker = hands_over.replace("NUMBER", str(number))
        with browser_with_service_worker(binary, USES_SERVICE_WORKER, worker) as (browser, server, _, _):
            server.add_page("/asks", **ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE)
            assert server.run("unload", "/page#pushed") is True
            files = browser.files()
            server.run("open", "/asks")
            server.wait_for_report("/worker.js", "handed over")
            if stays:
                time.sleep(1)
                assert browser.files() == files
            else:
                wait_until(lambda files=files: browser.files() != files, f"{number} ports are too many to wait")


def test_service_worker_navigates_a_page_that_is_away(binary):
    navigates = """
        onmessage = event => event.waitUntil((async () => {
            const page = (await clients.matchAll()).find(({ url }) => new URL(url).pathname === "/page");
            const result = await page.navigate("/new").then(({ url }) => new URL(url).pathname, String);
            await send({ why: "navigated", result });
        })());
    """
    for is_next_run in (False, True):
        with browser_with_service_worker(binary, USES_SERVICE_WORKER, navigates) as (browser, server, _, _):
            server.add_page("/asks", **ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE)
            server.add_page("/new")
            assert server.run("unload", "/page#pushed") is True
            if is_next_run:
                browser.stop()
                browser.start()
            server.run("open", "/asks")
            navigated = server.wait_for_report("/worker.js", "navigated")
            assert navigated["result"] == "/new", navigated
            server.run("show", "/new#pushed")
            assert server.requests_for_pages().count("/page") == 1


def test_service_worker_knows_the_frames_of_a_page_that_is_back(binary):
    names_clients = """
        onmessage = async ({ source }) => {
            const all = await clients.matchAll();
            source.postMessage(all.map(({ url }) => new URL(url).pathname).sort().join(" "));
        };
    """
    asks_for_clients = (
        USES_SERVICE_WORKER
        + """
        const frame = document.createElement("iframe");
        const frame_is_loaded = new Promise(resolve => frame.onload = resolve);
        frame.src = "/frame";
        document.body.append(frame);
        await frame_is_loaded;
        frame.contentWindow.history.replaceState(null, "", "/later-url-of-frame");
        document.addEventListener("resume", () => {
            serviceWorker.addEventListener("message", ({ data }) => tell(`clients: ${data}`), { once: true });
            serviceWorker.controller.postMessage("");
        });
    """
    )
    pages = {
        "/page": {"more": asks_for_clients},
        "/worker.js": service_worker(1, names_clients),
        "/frame": {"contents": "<!doctype html><p>a frame</p>"},
    }
    with running_browser(binary, pages=pages) as (browser, server):
        browser.start("/page")
        server.wait_for_report("/page", "loaded")
        for end in (None, browser.stop, browser.kill):
            assert server.run("unload", "/page#pushed") is True
            wait_until(lambda: len(browser.files("record")) == 1, "a later run may have the page")
            if end:
                pin_unloaded_page(browser, server)
                end()
                browser.start()
                server.run("pin", "/page#pushed", pinned=False)
            server.run("show", "/page#pushed")
            told = server.wait_for_report_that_starts_with("/page", "clients: ")["why"]
            assert told == "clients: /frame /page", (told, end)


def test_page_with_a_frame_that_listens_to_service_workers_is_not_saved(binary):
    adds_frame = (
        USES_SERVICE_WORKER
        + """
        const frame = document.createElement("iframe");
        document.body.append(frame);
    """
    )
    for more, is_saved in (
        (adds_frame, True),
        (adds_frame + "frame.contentWindow.navigator.serviceWorker.onmessage = () => {};", False),
    ):
        with browser_with_service_worker(binary, more) as (browser, server, before, _):
            server.run("unload", "/page#pushed")
            assert len(browser.files()) == is_saved, more
            if is_saved:
                server.run("show", "/page#pushed")
                assert server.wait_for_report("/page", "shown")["life"] == before["life"]


MAKES_BLOB_URL = """
    const url = URL.createObjectURL(new Blob(["text of the page"]));
    localStorage.setItem("url", url);
    const tell_blob = async () => {
        heard.push(url, await fetch(url).then(response => response.text(), error => error.name));
        tell("blob");
    };
    document.addEventListener("visibilitychange", () => document.hidden || tell_blob());
    await tell_blob();
"""


def test_blob_urls_of_a_page_come_back(binary):
    with running_browser(binary, "/page", pages={"/page": {"more": MAKES_BLOB_URL}}) as (browser, server):
        before = server.report("/page", "blob")
        server.report("/page", "loaded")
        for end in (None, browser.stop, browser.kill):
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files("record")) == 1
            pin_unloaded_page(browser, server)
            if end:
                end()
                browser.start()
            server.run("pin", "/page#pushed", pinned=False)
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "blob")
            assert after["life"] == before["life"], after
            assert after["heard"][-2:] == before["heard"], after


def test_others_use_the_blob_urls_of_a_page_that_is_away(binary):
    uses_blob_url = """
        const url = localStorage.getItem("url");
        heard.push(await fetch(url).then(response => response.text(), error => error.name));
    """
    pages = {
        "/page": {"more": MAKES_BLOB_URL},
        "/uses": {"more": uses_blob_url, "types_text": False},
        "/revokes": {"more": uses_blob_url + "URL.revokeObjectURL(url);", "types_text": False},
        "/uses-again": {"more": uses_blob_url, "types_text": False},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "blob")
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        for path, heard in (
            ("/uses", "text of the page"),
            ("/revokes", "text of the page"),
            ("/uses-again", "TypeError"),
        ):
            server.run("open", path)
            assert server.wait_for_report(path, "loaded")["heard"] == [heard], path
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "blob")
        assert after["life"] == before["life"], after
        assert after["heard"][-2:] == [before["heard"][-2], "TypeError"], after


def test_blob_url_that_was_revoked_while_its_page_was_away_stays_revoked(binary):
    makes_another_url = """
        const other_url = URL.createObjectURL(new Blob(["another text"]));
        const tell_other = async () => {
            heard.push(await (await fetch(other_url)).text());
            tell("other blob");
        };
        document.addEventListener("visibilitychange", () => document.hidden || tell_other());
    """
    uses = 'heard.push(await fetch(localStorage.getItem("url")).then(() => "it is there", error => error.name));'
    pages = {
        "/page": {"more": MAKES_BLOB_URL + makes_another_url},
        "/revokes": {"more": 'URL.revokeObjectURL(localStorage.getItem("url"));', "types_text": False},
        "/uses": {"more": uses, "types_text": False},
    }
    # The run that knows of it is the one of the page, or one in which nobody has come back to the page yet.
    for runs_before, runs_after in ((0, 1), (0, 2), (1, 1)):
        with running_browser(binary, "/page", pages=pages) as (browser, server):

            def go_on_in_later_run(number_of_runs):
                for _ in range(number_of_runs):
                    browser.stop()
                    browser.start()
                    server.run("describe", "about:blank")

            before = server.report("/page", "blob")
            server.report("/page", "loaded")
            assert server.run("unload", "/page#pushed") is True
            go_on_in_later_run(runs_before)
            server.run("open", "/revokes")
            server.wait_for_report("/revokes", "loaded")
            server.run("close", "/revokes#pushed")
            go_on_in_later_run(runs_after)
            close_tabs_beside_unopened_page(server)
            # The page asks for both at once.
            heard = []
            missing = {"blob", "other blob"}
            while missing:
                after = server.reports.get(timeout=TIMEOUT)
                if after["path"] == "/page":
                    assert after["life"] == before["life"], after
                    heard += after["heard"]
                    missing.discard(after["why"])
            assert "TypeError" in heard and "another text" in heard and "text of the page" not in heard, heard
            server.run("open", "/uses")
            assert server.wait_for_report("/uses", "loaded")["heard"] == ["TypeError"]


def test_blob_url_that_was_revoked_before_the_user_came_back_stays_revoked_after_a_kill(binary):
    revokes = 'URL.revokeObjectURL(localStorage.getItem("url")); await cookieStore.getAll();'
    pages = {"/page": {"more": MAKES_BLOB_URL}, "/revokes": {"more": revokes, "types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "blob")
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files("record")) == 1
        pin_unloaded_page(browser, server)
        server.run("open", "/revokes")
        server.wait_for_report("/revokes", "loaded")
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "blob")
        assert (after["life"], after["heard"][-1]) == (before["life"], "TypeError"), after
        assert browser.files("record") == [], "the file says that the URL is still there"
        browser.kill()
        browser.start()
        after = server.wait_for_report("/page", "blob")
        assert after["life"] != before["life"], after


def unload_and_tell(browser, server):
    before = server.report("/page", "loaded")
    assert server.run("unload", "/page#pushed") is True
    server.run("pin", "/page#pushed")
    browser.wait_for_session("/page#pushed", "pinned")
    assert len(browser.files("record")) == 1
    server.run("open", "/teller")
    next_report(server, "/teller", "told")
    server.requests_for_pages()
    return before


def test_page_that_has_something_to_hear_is_loaded_again_after_a_kill(binary):
    pages = {"/page": {"more": HEARS_OF_OTHERS}, "/teller": {"more": TELLS_OTHERS, "types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_and_tell(browser, server)
        browser.kill()
        browser.start()
        server.run("show", "/page#pushed")
        after = next_report(server, "/page", "loaded")
        assert after["life"] != before["life"], after


def test_page_hears_in_the_next_run_of_what_others_did_before(binary):
    pages = {"/page": {"more": HEARS_OF_OTHERS}, "/teller": {"more": TELLS_OTHERS, "types_text": False}}
    for tab_is_not_opened_yet in (False, True):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            if tab_is_not_opened_yet:
                before = server.report("/page", "loaded")
                assert server.run("unload", "/page#pushed") is True
                browser.stop()
                browser.start()
                server.run("open", "/teller")
                next_report(server, "/teller", "told")
                server.requests_for_pages()
                close_tabs_beside_unopened_page(server, "/teller#pushed")
            else:
                before = unload_and_tell(browser, server)
                browser.stop()
                browser.start()
                server.run("show", "/page#pushed")
            after = next_report(server, "/page", "heard")
            assert after["life"] == before["life"], after
            assert sorted(after["log"]) == sorted(what_teller_did(server)), after["log"]
            assert "/page" not in server.requests_for_pages()


def test_page_hears_what_it_missed_before_what_it_does_once_it_is_visible(binary):
    page = """
        const log = [];
        new BroadcastChannel("news").onmessage = ({ data }) => log.push(data);
        addEventListener("storage", ({ newValue }) => log.push(`storage: ${newValue}`));
        cookieStore.addEventListener("change", ({ changed: [{ value }] }) => log.push(`cookie: ${value}`));
        const { port1, port2 } = new MessageChannel();
        port1.onmessage = () => {
            log.push("what the page did");
            tell(`log ${JSON.stringify(log)}`);
        };
        document.addEventListener("resume", () => log.splice(0));
        document.addEventListener("visibilitychange", () => {
            if (document.hidden)
                return;
            log.push(`visible with ${localStorage.getItem("key")} and ${document.cookie}`);
            port2.postMessage("");
        });
    """
    teller = """
        let round = 0;
        document.addEventListener("visibilitychange", async () => {
            if (document.hidden)
                return;
            ++round;
            localStorage.setItem("key", `value ${round}`);
            document.cookie = `name=${round}`;
            new BroadcastChannel("news").postMessage(`message ${round}`);
            // The browser process has heard of all once it has answered.
            await cookieStore.getAll();
            tell(`told ${round}`);
        });
    """
    pages = {
        "/page": {"more": page},
        "/teller": {"more": teller, "types_text": False},
        "/other": {"types_text": False},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        server.wait_for_report("/page", "loaded")
        for path in ("/teller", "/other"):
            server.run("open", path)
            server.wait_for_report(path, "loaded")
        # The browser says that the tab is visible while the process of the page starts, and each time at another moment.
        for number in range(1, 21):
            assert server.run("unload", "/page#pushed") is True
            server.run("show", "/teller#pushed")
            server.wait_for_report("/teller", f"told {number}")
            server.run("show", "/page#pushed")
            report = server.wait_for_report_that_starts_with("/page", "log ")
            assert json.loads(report["why"].removeprefix("log ")) == [
                f"visible with value {number} and name={number}",
                f"storage: value {number}",
                f"cookie: {number}",
                f"message {number}",
                "what the page did",
            ], (number, report)
            server.run("show", "/other#pushed")


def test_page_goes_on_after_others_wrote_what_it_does_not_listen_to(binary):
    pages = {
        "/page": {"more": "new BroadcastChannel('other news').onmessage = () => {};"},
        "/writes-storage": WRITES_STORAGE,
        "/writes-database": WRITES_DATABASE,
        "/sends-message": {"more": 'new BroadcastChannel("news").postMessage("");', "types_text": False},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        (record,) = browser.files("record")
        for path, why in (("/writes-storage", "loaded"), ("/writes-database", "stored"), ("/sends-message", "loaded")):
            server.run("open", path)
            server.report(path, why)
        assert record in browser.files("record")
        server.run("show", "/page#pushed")
        check_that_page_went_on(before, server.report("/page", "shown"))


# A page does not come back without the caches that it has, which shows once some of its objects are there.
HEARS_NUMBERS = """
    new BroadcastChannel("news").onmessage = ({ data }) => {
        heard.push(data.number);
        if (data.is_last)
            tell("heard all");
    };
"""


def tells_much(first_number):
    # More than half of what may wait for a page.
    return {
        "more": f"""
            const channel = new BroadcastChannel("news");
            for (let i = 0; i < 9; ++i)
                channel.postMessage({{ number: {first_number} + i, is_last: i === 8, bytes: new Uint8Array(1024 * 1024) }});
            tell("told");
            return;
        """,
        "types_text": False,
    }


def check_that_hidden_page_heard_all(server, before, first_number):
    after = server.wait_for_report("/page", "heard all")
    assert after["life"] == before["life"], after
    numbers = [what for what in after["heard"] if isinstance(what, int)]
    assert numbers == [*range(first_number, first_number + 9)], after
    assert "visible" not in after["heard"], after


def is_unloaded(server, path):
    return server.run("describe", path)["discarded"]


def test_hidden_page_wakes_before_too_much_waits_for_it(binary):
    pages = {"/page": {"more": HEARS_NUMBERS}, "/teller": tells_much(0), "/another-teller": tells_much(100)}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        (page,) = browser.files()

        server.run("open", "/teller")
        check_that_hidden_page_heard_all(server, before, 0)
        assert is_unloaded(server, "/page#pushed"), "a page that only wakes for a moment does not count as loaded"
        assert page not in browser.files()
        wait_until(browser.files, "the page is unloaded again")
        assert is_unloaded(server, "/page#pushed")

        server.run("open", "/another-teller")
        check_that_hidden_page_heard_all(server, before, 100)
        wait_until(lambda: not is_unloaded(server, "/page#pushed"), "the page that has to wake so often stays loaded")

        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "shown")
        assert (after["life"], after["counter"]) == (before["life"], before["counter"] + 1), after
        assert server.requests_for_pages() == ["/page", "/teller", "/another-teller"]


def test_page_that_the_user_shows_while_it_is_awake_stays_loaded(binary):
    pages = {"/page": {"more": HEARS_NUMBERS}, "/teller": tells_much(0), "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        server.run("open", "/teller")
        check_that_hidden_page_heard_all(server, before, 0)
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "shown")["life"] == before["life"]
        server.run("open", "/other")
        time.sleep(TIME_AWAKE_IN_BACKGROUND + 1)
        assert not is_unloaded(server, "/page#pushed")


def test_page_that_cannot_wake_waits_for_the_user(binary):
    pages = {"/page": {"more": HEARS_NUMBERS}, "/teller": tells_much(0)}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        damage(*browser.files())
        server.run("open", "/teller")
        server.report("/teller", "told")
        wait_until(lambda: "is not saved: CouldNotBeWoken" in browser.log.read_text(errors="replace"), "waking fails")
        assert is_unloaded(server, "/page#pushed")
        assert server.requests_for_pages() == ["/page", "/teller"]
        server.run("show", "/page#pushed")
        assert server.report("/page", "loaded")["turn"] == 1
        assert server.requests_for_pages() == ["/page"]


def test_page_of_the_last_run_wakes_before_too_much_waits_for_it(binary):
    pages = {"/page": {"more": HEARS_NUMBERS}, "/teller": tells_much(0), "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        server.run("open", "/other")
        server.report("/other", "loaded")
        browser.stop()
        browser.start()
        server.run("open", "/teller")
        check_that_hidden_page_heard_all(server, before, 0)
        assert is_unloaded(server, "/page#pushed")
        wait_until(browser.files, "the page is unloaded again")
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "shown")["life"] == before["life"]
        assert server.requests_for_pages() == ["/page", "/other", "/teller"]


HOLDS_CACHE = """
    caches.open("box").then(cache => {
        window.cache_of_page = cache;
        next_frame(() => next_frame(() => tell("cached")));
    });
"""
DELETES_CACHE = {"more": 'caches.delete("box").then(() => tell("deleted")); return;', "types_text": False}
# It takes a while to save such a page, and to load it.
MANY_OBJECTS = "window.many = Array.from({ length: 3000000 }, (_, index) => ({ index }));"
TAKES_LONG_TO_LOAD = "window.many = Array.from({ length: 300000 }, (_, index) => ({ index }));"


def test_page_that_loads_halfway_is_loaded_again_by_another_process(binary):
    pages = {"/page": {"more": HOLDS_CACHE + "return;"}, "/deletes-cache": DELETES_CACHE}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "cached")
        assert server.run("unload", "/page#pushed") is True
        server.run("open", "/deletes-cache")
        server.report("/deletes-cache", "deleted")
        server.requests_for_pages()
        server.run("show", "/page#pushed")
        after = server.report("/page", "cached")
        assert (after["turn"], after["counter"]) == (1, 2), after
        assert after["life"] != before["life"], (before, after)
        assert server.requests_for_pages() == ["/page"]
        browser.wait_until_renderer_of_failed_load_ended()


# A clock that stood still tells that the script goes on after it was saved.
TELLS_WHEN_IT_GOES_ON = """
    let last_time = Date.now();
    setInterval(() => {
        const time = Date.now();
        if (time - last_time > 300)
            tell("went on");
        last_time = time;
    }, 10);
"""
WORKER = (
    """
    const life = Math.random();
    const tell = why => fetch(`/report?${encodeURIComponent(JSON.stringify({ why, life, path: location.pathname }))}`);
    tell("ready");
"""
    + TELLS_WHEN_IT_GOES_ON
)


def lives_that_are_ready(server):
    lives = {}
    while len(lives) < 3:
        report = server.reports.get(timeout=TIMEOUT)
        if report["why"] == "ready":
            lives[report["path"]] = report["life"]
    return set(lives.values())


def test_page_does_not_go_on_without_its_worker(binary):
    has_workers = """
        let ready = 0;
        window.workers = ["/worker", "/other-worker"].map(url => new Worker(url));
        for (const worker of workers) {
            worker.onmessage = () => {
                if (++ready !== workers.length)
                    return;
                tell("ready");
                internals.savePage("PATH");
            };
        }
    """
    keeps_new_interface = 'self.kept = self.ManagedMediaSource; postMessage("ready");'
    with running_browser(binary, pages={}) as (browser, server):
        path = browser.profile.with_name("saved-page")
        result = path.with_name("saved-page.result")
        more = has_workers.replace("PATH", str(path)) + TELLS_WHEN_IT_GOES_ON + "return;"
        server.add_page("/page", more=more)
        server.add_page("/worker", contents=WORKER + 'postMessage("ready");', content_type="text/javascript")
        server.add_page("/other-worker", contents=WORKER + keeps_new_interface, content_type="text/javascript")

        # NB: A renderer in its sandbox can't write the file.
        browser.start("/page", options=["--disable-sandbox", "--expose-experimental-interfaces"])
        lives_before = lives_that_are_ready(server)
        wait_until(result.exists, "the page is saved")
        assert result.read_text().startswith("saved "), result.read_text()
        browser.stop()
        server.lives_that_reported()
        server.requests_for_pages()

        # The page and one worker are as they have to be. The other one keeps an interface that this browser has none of.
        browser.use_new_profile(browser.profile.with_name("other-profile"))
        browser.start("/page#pushed", environment={"LADYBIRD_LOAD_PAGE": str(path)}, options=["--disable-sandbox"])
        lives_after = lives_that_are_ready(server)
        assert not lives_before & lives_after, (lives_before, lives_after)
        report = path.with_name("saved-page.load-result").read_text()
        assert report.startswith("not loaded: in a worker: ") and "ManagedMediaSource" in report, report
        assert sorted(server.requests_for_pages()) == ["/other-worker", "/page", "/worker"]
        browser.wait_until_renderer_of_failed_load_ended()
        assert server.lives_that_reported() <= lives_after


def test_user_input_during_a_failed_load_reaches_no_page(binary):
    hears_of_input = """
        for (const name of ["pointermove", "mousedown", "click", "keydown", "input", "beforeunload", "pagehide"])
            addEventListener(name, () => tell(name), true);
        return;
    """
    pages = {"/page": {"more": TAKES_LONG_TO_LOAD + HOLDS_CACHE + hears_of_input}, "/deletes-cache": DELETES_CACHE}
    mouse = [
        {"type": "pointerMove", "origin": "viewport", "x": 20, "y": 20},
        {"type": "pointerDown", "button": 0},
        {"type": "pointerUp", "button": 0},
    ]
    actions = [
        {"type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"}, "actions": mouse},
        {"type": "key", "id": "keys", "actions": [{"type": "keyDown", "value": "a"}, {"type": "keyUp", "value": "a"}]},
    ]
    with running_browser(binary, pages=pages) as (browser, server):
        with browser.under_webdriver() as (request, bidi):

            def windows():
                _, payload, _ = request("GET", "/window/handles")
                return set(payload["value"])

            (first_window,) = windows()
            unloaded_lives = set()
            # The user is early, in the middle of it, or late.
            for delay_in_milliseconds in range(0, 200, 10):
                windows_before = windows()
                server.run("open", "/page")
                unloaded_lives.add(server.report("/page", "cached")["life"])
                (window,) = windows() - windows_before
                request("POST", "/window", {"handle": window})
                assert server.run("unload", "/page#pushed") is True
                server.lives_that_reported()
                server.run("open", "/deletes-cache")
                server.report("/deletes-cache", "deleted")

                server.run("show", "/page#pushed")
                # NB: It gets an answer once the page has had the input, or never can.
                user = threading.Thread(target=request, args=("POST", "/actions", {"actions": actions}))
                user.start()
                time.sleep(delay_in_milliseconds / 1000)
                bidi.command("browsingContext.close", {"context": window, "promptUnload": True})
                user.join()
                request("POST", "/window", {"handle": first_window})
                is_gone = functools.partial(lambda window: window not in windows(), window)
                wait_until(is_gone, f"the tab that was closed after {delay_in_milliseconds} ms is gone")
                server.run("close", "/deletes-cache#pushed")
                assert not server.lives_that_reported() & unloaded_lives, delay_in_milliseconds
        assert browser.renderers_of_failed_loads()


# WebDriver opens its windows in the process of the page that is there, and such a page is not saved. So the extension
# opens this one.
class DrivenTab:
    def __init__(self, request, server, path):
        self.request = request
        windows_before = set(self.ask("GET", "/window/handles"))
        server.run("open", path)
        (window,) = set(self.ask("GET", "/window/handles")) - windows_before
        self.ask("POST", "/window", {"handle": window})
        self.wait_until_loaded()

    def ask(self, method, path, body=None):
        status, payload, response = self.request(method, path, body)
        assert status == 200, response
        return payload["value"]

    def run(self, script):
        return self.ask("POST", "/execute/sync", {"script": script, "args": []})

    # The tab shows an empty document at first.
    def wait_until_loaded(self):
        script = "return location.protocol === 'http:' && document.readyState === 'complete';"
        wait_until(lambda: self.run(script), "the page is loaded")

    def wait_until_shown(self):
        wait_until(lambda: self.run("return document.visibilityState;") == "visible", "the page is shown")

    def use_mouse(self, *actions):
        mouse = {"type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"}, "actions": actions}
        self.ask("POST", "/actions", {"actions": [mouse]})

    def type_key(self, key):
        actions = [{"type": "keyDown", "value": key}, {"type": "keyUp", "value": key}]
        self.ask("POST", "/actions", {"actions": [{"type": "key", "id": "keyboard", "actions": actions}]})

    # WebDriver gives keys to the process of the page only, this gives them to the frame that has the keyboard.
    def type_text(self, text):
        self.run(f"internals.sendTextThroughUIProcess({json.dumps(text)});")

    def run_in_frame(self, script):
        self.ask("POST", "/frame", {"id": 0})
        result = self.run(script)
        self.ask("POST", "/frame", {"id": None})
        return result


def test_selection_in_a_text_control_comes_back(binary):
    text = "written before"
    style = "<style>* { font: 20px monospace } #control { display: block; width: 240px }</style>"
    controls = {
        "/input": f'<input id="control" value="{text}">',
        "/textarea": f'<textarea id="control" rows="1">{text}</textarea>',
        "/editable": f'<div id="control" contenteditable>{text}</div>',
    }
    pages = {
        path: {"contents": f"<!doctype html>{style}{control}<p>beside it</p>"} for path, control in controls.items()
    }
    describe = """
        const { id, value, textContent, selectionStart, selectionEnd, selectionDirection } = document.activeElement;
        const { type, anchorNode, anchorOffset, focusNode, focusOffset } = getSelection();
        return {
            focused: id,
            text: value ?? textContent,
            offsets: [selectionStart ?? focusOffset, selectionEnd ?? anchorOffset, selectionDirection],
            selection: [type, anchorNode?.nodeName, anchorOffset, focusNode?.nodeName, focusOffset, `${getSelection()}`],
        };
    """
    select_what_is_beside = "getSelection().selectAllChildren(document.querySelector('p'));"
    keep_range = "window.range = getSelection().getRangeAt(0); window.node = getSelection().anchorNode;"
    range_is_kept = "return range === getSelection().getRangeAt(0) && node === getSelection().anchorNode;"

    with running_browser(binary, pages=pages) as (browser, server):
        with browser.under_webdriver() as (request, _):

            def open_and_drag_over_text(path):
                tab = DrivenTab(request, server, path)
                control = tab.run("return document.getElementById('control');")
                tab.use_mouse(
                    {"type": "pointerMove", "origin": control, "x": -20, "y": 0},
                    {"type": "pointerDown", "button": 0},
                    {"type": "pointerMove", "origin": control, "x": -60, "y": 0},
                    {"type": "pointerUp", "button": 0},
                )
                state = tab.run(describe)
                assert (state["focused"], state["text"]) == ("control", text), state
                assert 0 < state["offsets"][0] < state["offsets"][1] < len(text), state
                return tab

            for path in pages:
                for script in ("", keep_range, select_what_is_beside):
                    tab = open_and_drag_over_text(path)
                    tab.run(script)
                    before = tab.run(describe)
                    assert before["focused"] == "control", before
                    assert (before["selection"][1] == "P") == (script == select_what_is_beside), before
                    assert server.run("unload", path) is True
                    server.run("show", path)
                    tab.wait_until_loaded()
                    assert server.requests_for_pages() == [path], (path, script)
                    after = tab.run(describe)
                    assert after == before, (path, script, before, after)
                    if script == keep_range:
                        assert tab.run(range_is_kept) is True, path
                    if script != select_what_is_beside:
                        tab.type_key("!")
                        start, end, _ = before["offsets"]
                        assert tab.run(describe)["text"] == f"{text[:start]}!{text[end:]}", (path, before)
                    server.run("close", path)

            describe_range = """
                const { startContainer, startOffset, endContainer, endOffset } = range;
                return [startContainer.nodeName, startOffset, endContainer.nodeName, endOffset];
            """
            for path in ("/input", "/textarea"):
                for keep_control in ("", "window.removed = document.getElementById('control');"):
                    tab = open_and_drag_over_text(path)
                    tab.run(f"{keep_range} {keep_control} document.getElementById('control').remove();")
                    before = tab.run(describe_range)
                    assert before == ["BODY", 0, "BODY", 0], before
                    assert tab.run(range_is_kept) is True, path
                    assert server.run("unload", path) is True
                    server.run("show", path)
                    tab.wait_until_loaded()
                    assert server.requests_for_pages() == [path], path
                    assert tab.run(describe_range) == before, path
                    assert tab.run(range_is_kept) is True, path
                    tab.run("range.selectNodeContents(document.querySelector('p'));")
                    assert tab.run("return `${getSelection()}`;") == "beside it", path
                    server.run("close", path)


def test_user_types_on_where_the_caret_was(binary):
    style = "<style>body { margin: 0 } input, iframe { display: block; width: 200px; height: 40px; border: 0 }</style>"
    listen = """<script>
        const heard = [];
        for (const type of ["focus", "blur", "focusin", "focusout", "visibilitychange"])
            addEventListener(type, ({ target }) => heard.push([type, target.nodeName ?? "window"]), true);
        addEventListener("keydown", ({ key }) => heard.push(["keydown", key]), true);
    </script>"""
    field = f'<!doctype html>{style}<input id="field">{listen}'
    frame_of_other_site = """<iframe></iframe><script>
        document.querySelector("iframe").src = `http://localhost:${location.port}/field`;
    </script>"""
    pages = {
        "/field": {"contents": field},
        "/page": {"contents": f'{field}<iframe src="/field"></iframe>'},
        "/page-around-page": {"contents": f'<!doctype html>{style}<iframe src="/page"></iframe>'},
        "/page-of-two-sites": {"contents": f"{field}{frame_of_other_site}"},
    }
    describe = """
        const describe = window => {
            const { field, heard, document, frames } = window;
            return {
                text: field?.value,
                focused: document.activeElement.nodeName,
                hasFocus: document.hasFocus(),
                heard: heard?.splice(0),
                frame: frames[0] && describe(frames[0]),
            };
        };
        return describe(window);
    """

    def texts(state):
        return [state["text"], *(texts(state["frame"]) if state["frame"] else [])]

    def wait_for_texts(tab, expected):
        wait_until(lambda: texts(tab.run(describe)) == expected, "the text is in its field")

    def wait_for_text_in_frame(tab, expected):
        wait_until(lambda: tab.run_in_frame("return field.value;") == expected, "the text is in the frame")

    with running_browser(binary, pages=pages) as (browser, server):
        with browser.under_webdriver() as (request, _):

            def open_and_press(path, y):
                tab = DrivenTab(request, server, path)
                tab.use_mouse(
                    {"type": "pointerMove", "origin": "viewport", "x": 20, "y": y},
                    {"type": "pointerDown", "button": 0},
                    {"type": "pointerUp", "button": 0},
                )
                return tab

            for path, y, texts_before, texts_after in (
                ("/page", 20, ["ty", ""], ["typed", ""]),
                ("/page", 60, ["", "ty"], ["", "typed"]),
                ("/page-around-page", 20, [None, "ty", ""], [None, "typed", ""]),
            ):
                tab = open_and_press(path, y)
                tab.type_text("ty")
                wait_for_texts(tab, texts_before)
                server.run("open", "/field")
                server.run("show", path)
                tab.wait_until_shown()
                state_when_only_hidden = tab.run(describe)

                requests = server.requests_for_pages()
                assert server.run("unload", path) is True
                server.run("show", path)
                tab.wait_until_loaded()
                assert server.requests_for_pages() == [], requests
                state = tab.run(describe)
                assert state == state_when_only_hidden, (path, y, state, state_when_only_hidden)
                tab.type_text("ped")
                wait_for_texts(tab, texts_after)
                server.run("close", "/field")
                server.run("close", path)

            path = "/page-of-two-sites"
            # The frame would load again, so a text in it keeps the page from being unloaded.
            tab = open_and_press(path, 60)
            tab.type_text("ty")
            wait_for_text_in_frame(tab, "ty")
            server.requests_for_pages()
            assert server.run("unload", path) is False
            server.run("show", path)
            tab.wait_until_shown()
            tab.type_text("ped")
            wait_for_text_in_frame(tab, "typed")
            assert server.requests_for_pages() == []
            server.run("close", path)

            # Without any text the page is loaded again, and has the keyboard.
            tab = open_and_press(path, 60)
            assert tab.run("return document.activeElement.nodeName;") == "IFRAME"
            server.requests_for_pages()
            assert server.run("unload", path) is True
            server.run("show", path)
            tab.wait_until_loaded()
            assert server.requests_for_pages()[0] == path
            tab.type_text("x")
            wait_until(lambda: ["keydown", "x"] in tab.run("return heard;"), "the page hears the key")


def test_frame_that_loads_again_sees_the_frames_around_it(binary):
    page = """<!doctype html>
        <iframe name="first"></iframe>
        <iframe id="other"></iframe>
        <iframe srcdoc="text"></iframe>
        <iframe src="/own-frame"></iframe>
        <iframe name="last"></iframe>
        <script>
            other.src = `http://localhost:${location.port}/frame-of-other-site`;
            addEventListener("load", () => setTimeout(() => document.title = "loaded"));
        </script>
    """
    look_around = """<!doctype html><script>
        const frames_around = Array.from({ length: parent.length }, (_, index) => parent[index]);
        const places = [self, parent.first, parent.last].map(frame => frames_around.indexOf(frame));
        const report = { path: location.pathname, why: "loaded", count: parent.length, places };
        const tell = () => new Image().src = `/report?${encodeURIComponent(JSON.stringify(report))}`;
        addEventListener("load", () => setTimeout(tell));
    </script>"""
    pages = {
        "/page": {"contents": page},
        "/own-frame": {"contents": "<!doctype html>"},
        "/frame-of-other-site": {"contents": look_around},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):

        def check_what_the_frame_sees():
            report = server.report("/frame-of-other-site", "loaded")
            assert (report["count"], report["places"]) == (5, [1, 0, 4]), report

        check_what_the_frame_sees()
        server.run("wait_for_title", "/page", title="loaded")
        assert sorted(server.requests_for_pages()) == ["/frame-of-other-site", "/own-frame", "/page"]
        for _ in range(3):
            assert server.run("unload", "/page") is True
            server.run("show", "/page")
            check_what_the_frame_sees()
            assert not {"/page", "/own-frame"} & set(server.requests_for_pages())


def test_mouse_leaves_a_page_before_it_is_unloaded(binary):
    menu = """<!doctype html>
        <style>body { margin: 0 } #menu { width: 200px; height: 100px }</style>
        <div id="menu">open</div>
        <script>
            var menu = document.getElementById("menu");
            var heard = [];
            for (const type of ["mouseenter", "pointercancel", "click"])
                menu.addEventListener(type, () => heard.push(type));
            menu.onmouseleave = async () => {
                heard.push("mouseleave");
                await fetch("/answer");
                menu.textContent = "closed";
            };
            document.onfreeze = () => heard.push("freeze");
            document.onresume = () => heard.push("resume");
        </script>
    """
    pages = {
        "/menu": {"contents": menu},
        "/frame": {"contents": '<!doctype html><body style="margin: 0"><iframe src="/menu" frameborder="0"></iframe>'},
        "/answer": {"contents": "yes"},
    }
    describe = """
        const { menu, heard, navigator } = frames[0] ?? window;
        return [menu.textContent, heard, navigator.userActivation.hasBeenActive];
    """

    def move_to(x):
        return {"type": "pointerMove", "origin": "viewport", "x": x, "y": 50}

    def check(tab, *expected):
        assert tuple(tab.run(describe)) == expected, (tab.run(describe), expected)

    with running_browser(binary, pages=pages) as (browser, server):
        with browser.under_webdriver() as (request, _):
            for path in ("/menu", "/frame"):
                tab = DrivenTab(request, server, path)
                tab.use_mouse(move_to(50))
                check(tab, "open", ["mouseenter"], False)

                # The page is tried again until it has its answer.
                answer_may_come = server.held_paths["/answer"] = threading.Event()
                threading.Timer(0.5, answer_may_come.set).start()
                assert server.run("unload", path) is True
                assert answer_may_come.is_set()
                requests = server.requests_for_pages()
                server.run("show", path)
                tab.wait_until_loaded()
                assert server.requests_for_pages() == [], requests
                heard = ["mouseenter", "mouseleave", "freeze", "resume"]
                check(tab, "closed", heard, False)

                tab.use_mouse(move_to(60), move_to(70))
                check(tab, "closed", [*heard, "mouseenter"], False)
                server.run("close", path)

            # The user comes back before the page is saved.
            tab = DrivenTab(request, server, "/menu")
            tab.use_mouse(move_to(50))
            answer_may_come = server.held_paths["/answer"] = threading.Event()
            assert server.requests_for_pages() == ["/menu"]
            server.run("start_to_unload", "/menu")
            assert server.requests.get(timeout=TIMEOUT) == "/answer"
            server.run("show", "/menu")
            answer_may_come.set()
            wait_until(lambda: tab.run(describe)[0] == "closed", "the menu is closed")
            tab.use_mouse(move_to(60), move_to(70))
            _, heard, _ = tab.run(describe)
            assert [event for event in heard if event.startswith("mouse")] == ["mouseenter", "mouseleave", "mouseenter"]
            assert server.requests_for_pages() == []
            server.run("close", "/menu")

            tab = DrivenTab(request, server, "/menu")
            assert server.run("unload", "/menu") is True
            server.run("show", "/menu")
            tab.wait_until_loaded()
            check(tab, "open", ["freeze", "resume"], False)

            tab.use_mouse(move_to(50), {"type": "pointerDown", "button": 0})
            assert server.run("unload", "/menu") is True
            server.run("show", "/menu")
            tab.wait_until_loaded()
            tab.use_mouse({"type": "pointerUp", "button": 0})
            heard = ["freeze", "resume", "mouseenter", "pointercancel", "mouseleave", "freeze", "resume"]
            text, heard_by_now, _ = tab.run(describe)
            assert (text, heard_by_now[: len(heard)], "click" in heard_by_now) == ("closed", heard, False), heard_by_now


def test_what_the_user_does_during_a_failed_load_is_not_lost(binary):
    pages = {
        "/page": {"more": TAKES_LONG_TO_LOAD + HOLDS_CACHE + "return;"},
        "/deletes-cache": DELETES_CACHE,
        "/elsewhere": {},
        "/first": {},
    }
    with running_browser(binary, "/first", pages=pages) as (browser, server):
        server.report("/first", "loaded")

        def go_to_another_page():
            server.run("go", "/page#pushed", to="/elsewhere")

        def go_back():
            # The entry before is of the same document.
            server.run("go_back", "/page#pushed", steps=2)

        def close():
            server.run("close", "/page#pushed")

        def reload():
            server.run("reload", "/page#pushed")

        def start_to_show_page_that_fails():
            server.run("open", "/elsewhere")
            server.wait_for_report("/elsewhere", "loaded")
            server.run("go", "/elsewhere#pushed", to="/page")
            server.wait_for_report("/page", "cached")
            assert server.run("unload", "/page#pushed") is True
            server.run("open", "/deletes-cache")
            server.wait_for_report("/deletes-cache", "deleted")
            server.run("show", "/page#pushed")
            return time.monotonic()

        def wait_for_report_of(path):
            # NB: The page can have been loaded again before.
            while server.reports.get(timeout=TIMEOUT)["path"] != path:
                pass

        def close_tabs(*paths):
            for path in paths:
                server.run("close", path)
            server.run("wait_for_tabs", None, paths=["/first#pushed"])
            server.lives_that_reported()

        # The process of the page ends some time after the user came back, and that is the moment that matters.
        times = []
        for _ in range(3):
            failures = len(browser.renderers_of_failed_loads())
            start = start_to_show_page_that_fails()
            while len(browser.renderers_of_failed_loads()) == failures:
                assert time.monotonic() - start < TIMEOUT
                time.sleep(0.001)
            times.append(time.monotonic() - start)
            wait_for_report_of("/page")
            close_tabs("/page#pushed", "/deletes-cache#pushed")

        for action in (go_to_another_page, go_back, close, reload):
            for milliseconds in range(-20, 20, 2):
                start = start_to_show_page_that_fails()
                time.sleep(max(0, start + sorted(times)[1] + milliseconds / 1000 - time.monotonic()))
                action()
                if action is close:
                    close_tabs("/deletes-cache#pushed")
                    continue
                path = "/page" if action is reload else "/elsewhere"
                wait_for_report_of(path)
                close_tabs(f"{path}#pushed", "/deletes-cache#pushed")


def test_page_hears_of_what_happens_while_it_comes_back(binary):
    hears_of_others = """
        let times = 0;
        const hear = () => tell(`heard ${++times}`);
        new BroadcastChannel("news").onmessage = hear;
        addEventListener("storage", hear);
        next_frame(() => next_frame(() => tell("listens")));
        return;
    """
    page = {"more": TAKES_LONG_TO_LOAD + hears_of_others}
    for action in (
        'localStorage.setItem("key", String(Math.random()))',
        'new BroadcastChannel("news").postMessage("")',
    ):
        other_page = {"more": f'fetch("/act").then(() => {action});', "types_text": False}
        with running_browser(binary, "/page", pages={"/page": page, "/other": other_page}) as (browser, server):
            life = server.report("/page", "listens")["life"]
            for number, delay_in_milliseconds in enumerate(range(0, 200, 10), start=1):
                assert server.run("unload", "/page#pushed") is True
                server.run("open", "/other")
                server.wait_for_report("/other", "loaded")
                server.run("show", "/page#pushed")
                time.sleep(delay_in_milliseconds / 1000)
                server.permissions_to_act.put(None)
                # Each time once, whether it was still in its file or there already.
                assert server.wait_for_report("/page", f"heard {number}")["life"] == life, action
                server.run("close", "/other#pushed")
                server.run("wait_for_tabs", None, paths=["/page#pushed"])


TELLS_WHAT_COMES_BEFORE_RESUME = """
    const came_before = new Set();
    let waits_for_resume = false;
    const note = name => {
        if (waits_for_resume)
            came_before.add(name);
    };
    for (const name of ["visibilitychange", "focus", "blur"])
        addEventListener(name, () => note(name), true);
    setInterval(() => note("interval"), 1);
    const run_again_and_again = (name, ask) => ask(() => {
        note(name);
        run_again_and_again(name, ask);
    });
    run_again_and_again("timeout", steps => setTimeout(steps, 1));
    run_again_and_again("frame", steps => requestAnimationFrame(steps));
    run_again_and_again("idle period", steps => requestIdleCallback(steps));
    run_again_and_again("end of an idle period", steps => requestIdleCallback(steps, { timeout: 1 }));
    run_again_and_again("signal", steps => AbortSignal.timeout(1).addEventListener("abort", steps));
    document.addEventListener("freeze", () => {
        waits_for_resume = true;
        tell("freezes");
        fetch("/act");
    });
    document.addEventListener("resume", () => {
        waits_for_resume = false;
        tell(`before resume: ${[...came_before].join(", ") || "nothing"}`);
        came_before.clear();
    });
"""


def test_page_hears_that_it_goes_on_before_anything_else(binary):
    pages = {"/page": {"more": TELLS_WHAT_COMES_BEFORE_RESUME}, "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        life = server.report("/page", "loaded")["life"]
        server.run("open", "/other")
        server.wait_for_report("/other", "loaded")

        def check_that_nothing_came_before_resume(moment):
            report = server.wait_for_report_that_starts_with("/page", "before resume")
            assert (report["life"], report["why"]) == (life, "before resume: nothing"), (moment, report)
            server.run("show", "/other#pushed")

        # The page still finishes what it has begun, and can't be saved before that.
        for delay_in_milliseconds in range(0, 500, 50):
            server.run("start_to_unload", "/page#pushed")
            server.wait_for_report("/page", "freezes")
            time.sleep(delay_in_milliseconds / 1000)
            server.run("show", "/page#pushed")
            server.permissions_to_act.put(None)
            check_that_nothing_came_before_resume(f"{delay_in_milliseconds} ms after the freeze event")

        for _ in range(3):
            server.permissions_to_act.put(None)
            assert server.run("unload", "/page#pushed") is True
            server.run("show", "/page#pushed")
            check_that_nothing_came_before_resume("back from the file")
        assert server.requests_for_pages().count("/page") == 1


TELLS_IN_WHICH_ORDER_IT_IS_SHOWN = """
    let order = [];
    for (const name of ["visibilitychange", "focus", "blur"]) {
        addEventListener(name, ({ target }) => {
            const place = target === window ? "window" : target.nodeName;
            order.push(`${name === "visibilitychange" ? document.visibilityState : name} at ${place}`);
            if (name === "visibilitychange" && !document.hidden)
                setTimeout(() => tell(`order: ${order.splice(0).join(", ")}`), 500);
        }, true);
    }
    document.addEventListener("freeze", () => {
        tell("freezes");
        fetch("/act");
    });
"""


def test_page_is_visible_before_it_has_the_focus(binary):
    goes = ["blur at INPUT", "blur at window", "hidden at #document"]
    comes = ["visible at #document", "focus at window", "focus at INPUT"]
    pages = {"/page": {"more": TELLS_IN_WHICH_ORDER_IT_IS_SHOWN}, "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        server.report("/page", "loaded")
        server.run("open", "/other")
        server.wait_for_report("/other", "loaded")

        def order_once_shown():
            server.run("show", "/page#pushed")
            server.permissions_to_act.put(None)
            order = server.wait_for_report_that_starts_with("/page", "order: ")["why"]
            server.run("show", "/other#pushed")
            return order.removeprefix("order: ").split(", ")

        # A page that stayed loaded hears of the focus right away, but of its visibility in a task.
        order = order_once_shown()
        assert sorted(order) == sorted(goes + comes), order
        server.permissions_to_act.get(timeout=TIMEOUT)

        server.run("start_to_unload", "/page#pushed")
        server.wait_for_report("/page", "freezes")
        order = order_once_shown()
        assert (sorted(order[:3]), order[3:]) == (goes, comes), order

        server.permissions_to_act.put(None)
        assert server.run("unload", "/page#pushed") is True
        order = order_once_shown()
        assert (sorted(order[:3]), order[3:]) == (goes, comes), order
        assert server.requests_for_pages().count("/page") == 1


SCROLLS_WHILE_HIDDEN = """
    const order = [];
    for (const type of ["scroll", "scrollend"])
        document.addEventListener(type, () => order.push(type));
    document.addEventListener("visibilitychange", () => {
        if (!document.hidden)
            return;
        order.length = 0;
        scrollTo({ top: scrollY + 400, behavior: "BEHAVIOR" }).then(() => {
            order.push("promise");
            tell(`scrolled: ${order}`);
        });
    });
"""


def test_page_that_scrolls_while_it_is_hidden_goes_on(binary):
    for behavior in ("instant", "smooth"):
        pages = {"/page": {"more": SCROLLS_WHILE_HIDDEN.replace("BEHAVIOR", behavior)}, "/other": {"types_text": False}}
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = server.report("/page", "loaded")
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            assert server.run("unload", "/page#pushed") is True
            server.run("show", "/page#pushed")
            after = server.wait_for_report_that_starts_with("/page", "scrolled")
            assert after["why"] == "scrolled: scroll,scrollend,promise", (behavior, after)
            assert (after["life"], after["scroll"]) == (before["life"], before["scroll"] + 400), (behavior, after)


# These get their listeners back after the page has its storage.
MANY_LISTENERS = """
    window.many = Array.from({ length: 200000 }, () => new EventTarget());
    many.forEach(target => target.addEventListener("event", () => {}));
"""


def test_page_reads_what_others_stored_while_it_came_back(binary):
    # Nobody tells the page of these, as it listens to no changes of the storage.
    stores = """
        tell("ready");
        await fetch("/act");
        let count = 0;
        for (const end = performance.now() + 2000; performance.now() < end; ++count) {
            localStorage.setItem(`number ${count}`, "");
            for (const next = performance.now() + 0.1; performance.now() < next;);
        }
        localStorage.setItem("count", count);
        return;
    """
    reads = """
        localStorage.getItem("number 0");
        document.addEventListener("resume", async () => {
            while (localStorage.getItem("count") === null)
                await new Promise(resolve => setTimeout(resolve, 10));
            const numbers = Array.from({ length: Number(localStorage.getItem("count")) }, (_, number) => number);
            const missing = numbers.filter(number => localStorage.getItem(`number ${number}`) === null);
            window.describe_worker = () => ({ count: numbers.length, missing });
            tell("read");
        });
    """
    pages = {"/page": {"more": MANY_LISTENERS + reads}, "/stores": {"more": stores, "types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        server.run("open", "/stores")
        server.wait_for_report("/stores", "ready")
        server.permissions_to_act.put(None)
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "read")
        assert after["life"] == before["life"], after
        assert after["count"] > 0 and after["missing"] == [], after


HOLDS_WHAT_NO_FILE_HAS = 'window.drop = new DragEvent("drop", { dataTransfer: new DataTransfer() });'


# What script writes into a field by itself is no input of the user.
USER_TYPED = {"more": 'internals.sendText(field, "!");'}
ASKS_BEFORE_IT_CLOSES = 'addEventListener("beforeunload", event => event.preventDefault());'


def test_page_with_typed_text_that_asks_before_it_closes_goes_on(binary):
    types_on = 'document.addEventListener("resume", () => internals.sendText(field, "?"));'
    page = {"more": USER_TYPED["more"] + ASKS_BEFORE_IT_CLOSES + types_on}
    with running_browser(binary, "/page", pages={"/page": page}) as (browser, server):
        text = server.report("/page", "loaded")["text"]
        for _ in range(3):
            text += "?"
            assert unload_and_show_page(browser, server)["text"] == text
        assert server.requests_for_pages() == ["/page"]


def test_page_with_typed_text_goes_on_whatever_others_do(binary):
    pages = {
        "/page": {
            "more": HOLDS_DATABASE_AND_CHANNEL
            + USER_TYPED["more"]
            + """
                let messages = 0;
                channel.onmessage = () => ++messages === 20 && tell("heard all");
                database.onclose = () => tell("the database is closed");
            """,
        },
        "/upgrades-database": opens_database("open_database(2)"),
        "/makes-database-again": opens_database("""
            new Promise(resolve => indexedDB.deleteDatabase("database").onsuccess = resolve).then(() => open_database(1))
        """),
        "/sends-too-much": {
            "more": """
                const channel = new BroadcastChannel("news");
                for (let i = 0; i < 20; ++i)
                    channel.postMessage("x".repeat(1024 * 1024));
                tell("done");
                return;
            """,
            "types_text": False,
        },
    }
    for path, reaction in (
        ("/upgrades-database", "the database is closed"),
        # It has the same object stores, so the page goes on with it.
        ("/makes-database-again", "shown"),
        ("/sends-too-much", "heard all"),
    ):
        for end in (None, Browser.stop, Browser.kill):
            with running_browser(binary, "/page", pages=pages) as (browser, server):
                before = unload_for_next_run(browser, server)
                server.run("open", path)
                server.wait_for_report(path, "done")
                if end:
                    # The browser writes the record again a moment later, and once more if not all had come by then.
                    time.sleep(4)
                    end(browser)
                    browser.start()
                server.run("show", "/page#pushed")
                after = server.wait_for_report("/page", reaction)
                assert (after["life"], after["text"]) == (before["life"], before["text"]), (path, end, before, after)
                assert "/page" not in server.requests_for_pages()


def test_page_with_typed_text_goes_on_after_a_kill_right_after_others_wrote(binary):
    hears = 'addEventListener("storage", ({ newValue }) => tell(newValue));'
    stores = 'localStorage.setItem("key", "stored"); await cookieStore.getAll();'
    pages = {"/page": {"more": USER_TYPED["more"] + hears}, "/stores": {"more": stores, "types_text": False}}
    for record_is_written_again in (False, True):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = unload_for_next_run(browser, server)
            (record_before,) = (record.read_bytes() for record in browser.files("record"))
            server.run("open", "/stores")
            server.wait_for_report("/stores", "loaded")
            while record_is_written_again and [record.read_bytes() for record in browser.files("record")] in (
                [],
                [record_before],
            ):
                time.sleep(0.1)
            browser.kill()
            browser.start()
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "stored" if record_is_written_again else "shown")
            assert (after["life"], after["text"]) == (before["life"], before["text"]), (record_is_written_again, after)


def test_page_with_typed_text_has_the_newest_items_after_a_kill(binary):
    hears = """
        const numbers = [];
        addEventListener("storage", ({ newValue }) => numbers.push(Number(newValue)));
        window.describe_worker = () => ({ numbers, stored_number: Number(localStorage.getItem("number")) });
        document.addEventListener("resume", () => setTimeout(() => tell("later"), 500));
    """
    pages: dict[str, dict] = {"/page": {"more": USER_TYPED["more"] + hears}}
    for number in (1, 2):
        stores = f'localStorage.setItem("number", {number}); await cookieStore.getAll();'
        pages[f"/stores-{number}"] = {"more": stores, "types_text": False}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_for_next_run(browser, server)
        server.run("open", "/stores-1")
        server.wait_for_report("/stores-1", "loaded")
        # The browser writes the record again a moment later, and is killed before it does so for the second number.
        time.sleep(3)
        server.run("open", "/stores-2")
        server.wait_for_report("/stores-2", "loaded")
        browser.kill()
        browser.start()
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "later")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after
        assert (after["numbers"], after["stored_number"]) == ([1, 2], 2), after


def test_record_of_a_page_with_typed_text_waits_longer_while_others_keep_writing(binary):
    hears = """
        const numbers = [];
        addEventListener("storage", ({ newValue }) => numbers.push(Number(newValue)));
        window.describe_worker = () => ({ numbers, stored_number: Number(localStorage.getItem("number")) });
        document.addEventListener("resume", () => setTimeout(() => tell("later"), 500));
    """
    count = (
        'document.title = Number(localStorage.getItem("number")) + 1; localStorage.setItem("number", document.title);'
    )
    pages = {
        "/page": {"more": USER_TYPED["more"] + hears},
        "/counts-once": {"more": count, "types_text": False},
        "/counts": {"more": f"setInterval(() => {{ {count} }}, 100);", "types_text": False},
    }

    def kill_and_show_page(browser, server, before):
        browser.kill()
        browser.start()
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "later")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after
        return after

    def times_of_records_until(end, browser):
        times = set()
        while time.monotonic() < end:
            with contextlib.suppress(FileNotFoundError):
                times |= {record.stat().st_mtime_ns for record in browser.files("record")}
            time.sleep(0.05)
        return times

    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_for_next_run(browser, server)
        first_record = {record.stat().st_mtime_ns for record in browser.files("record")}
        server.run("open", "/counts-once")
        server.wait_for_report("/counts-once", "loaded")
        assert len(times_of_records_until(time.monotonic() + 5, browser) - first_record) == 1
        # The other page counts once more in the next run.
        assert kill_and_show_page(browser, server, before)["numbers"][0] == 1

    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_for_next_run(browser, server)
        server.run("open", "/counts")
        server.wait_for_report("/counts", "loaded")
        # They are due after 1, 3, 7 and 15 seconds.
        times = times_of_records_until(time.monotonic() + 20, browser)
        assert 3 <= len(times) <= 6, times
        number = int(server.run("describe", "/counts#pushed")["title"])
        after = kill_and_show_page(browser, server, before)
        assert after["stored_number"] >= number and after["numbers"][-1] >= number, (number, after)


def test_page_with_typed_text_goes_on_without_its_shared_worker(binary):
    has_worker = (
        USER_TYPED["more"]
        + """
        const worker = new SharedWorker("/worker.js");
        worker.onerror = () => tell("the worker is gone");
        await new Promise(resolve => { worker.port.onmessage = resolve; });
    """
    )
    for steps in (
        "",
        'await new Promise(resolve => navigator.locks.request("lock", () => new Promise(() => resolve())));',
    ):
        contents = f"""
            onconnect = async ({{ ports: [port] }}) => {{
                port.onmessage = () => close();
                {steps}
                port.postMessage("ready");
            }};
        """
        pages = {
            "/page": {"more": has_worker},
            "/worker.js": {"contents": contents, "content_type": "text/javascript"},
            "/ends-worker": {
                "more": 'new SharedWorker("/worker.js").port.postMessage("close");',
                "types_text": False,
            },
            "/other": {"more": 'window.worker = new SharedWorker("/worker.js");', "types_text": False},
        }
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = server.wait_for_report("/page", "loaded")
            if steps:
                # A worker that has a lock can't be saved when the browser quits.
                assert server.run("unload", "/page#pushed") is True
                server.run("pin", "/page#pushed")
                browser.wait_for_session("/page#pushed", "pinned")
                browser.stop()
                browser.start()
            else:
                server.run("open", "/other")
                server.wait_for_report("/other", "loaded")
                assert server.run("unload", "/page#pushed") is True
                server.run("open", "/ends-worker")
                server.wait_for_report("/ends-worker", "loaded")
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "the worker is gone")
            assert (after["life"], after["text"]) == (before["life"], before["text"]), (steps, before, after)


def test_page_with_typed_text_goes_on_without_the_answer_of_its_service_worker(binary):
    asks = ASKS_SERVICE_WORKER + USER_TYPED["more"] + ASKS_BEFORE_IT_CLOSES
    with browser_with_service_worker(binary, asks) as (browser, server, before, answer_may_come):
        assert server.run("unload", "/page#pushed") is True
        pin_unloaded_page(browser, server)
        browser.stop()
        answer_may_come.set()
        browser.start()
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "shown")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), (before, after)


def test_page_that_cannot_be_saved(binary):
    pages = {
        "/drop": {"more": HOLDS_WHAT_NO_FILE_HAS, "types_text": False},
        "/typed": {
            "more": HOLDS_WHAT_NO_FILE_HAS + 'internals.sendText(field, "typed");',
            "types_text": False,
        },
        "/asks": {"more": HOLDS_WHAT_NO_FILE_HAS + USER_TYPED["more"] + ASKS_BEFORE_IT_CLOSES},
    }
    for path in pages:
        with running_browser(binary, path, pages=pages) as (browser, server):
            before = server.report(path, "loaded")
            server.requests_for_pages()
            # What the user typed keeps the tab loaded, since nothing would bring it back.
            is_unloaded = server.run("unload", f"{path}#pushed")
            assert is_unloaded is (path == "/drop"), path
            assert browser.files() == []
            server.run("show", f"{path}#pushed")
            after = server.report(path, "loaded" if is_unloaded else "shown")
            assert is_unloaded or after["text"] == before["text"], (before, after)
            assert server.requests_for_pages() == ([path] if is_unloaded else []), path


def check_that_hidden_page_is_not_saved(binary, more, refusal):
    pages = {
        "/page": {"more": more, "types_text": False},
        "/other": {"types_text": False},
        "/worker": {
            "contents": 'navigator.locks.request("lock", () => new Promise(() => {}));',
            "content_type": "text/javascript",
        },
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        server.report("/page", "loaded")
        server.run("open", "/other")
        server.report("/other", "loaded")
        is_not_saved = f"is not saved: {refusal}"
        wait_until(
            lambda: is_not_saved in browser.log.read_text(errors="replace"), "no copy of the hidden page is made"
        )
        assert browser.files() == []
        assert server.run("unload", "/page#pushed") is True
        assert browser.files() == []
        server.run("show", "/page#pushed")
        assert server.report("/page", "loaded")["turn"] == 1


def test_page_that_takes_a_lock_before_it_rests_is_not_saved(binary):
    holds_lock_while_it_rests = """
        document.addEventListener("freeze", () => {
            navigator.locks.request("lock", () => new Promise(resolve => {
                document.addEventListener("resume", resolve);
            }));
        });
    """
    check_that_hidden_page_is_not_saved(binary, holds_lock_while_it_rests, "LockHeld")


def test_page_whose_worker_takes_a_lock_before_it_rests_is_not_saved(binary):
    has_worker_while_it_rests = """
        document.addEventListener("freeze", () => { window.worker = new Worker("/worker"); });
        document.addEventListener("resume", () => worker.terminate());
    """
    check_that_hidden_page_is_not_saved(binary, has_worker_while_it_rests, "LockHeld")


def test_page_whose_import_would_give_another_module_by_now_is_not_saved(binary):
    imports = 'await import("/module.js");'
    leads_import_elsewhere = """
        const import_map = document.createElement("script");
        import_map.type = "importmap";
        import_map.textContent = '{"imports": {"/": "/other/"}}';
        document.body.append(import_map);
    """
    module = {"contents": "export {};", "content_type": "text/javascript"}
    for more, is_saved in ((imports, True), (imports + leads_import_elsewhere, False)):
        pages = {"/page": {"more": more, "types_text": False}, "/module.js": module}
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            server.report("/page", "loaded")
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == is_saved, more


def unload_for_next_run(browser, server):
    before = server.report("/page", "loaded")
    assert server.run("unload", "/page#pushed") is True
    assert len(browser.files("record")) == 1
    # The next run opens a pinned tab without being asked to.
    server.run("pin", "/page#pushed")
    browser.wait_for_session("/page#pushed", "pinned")
    server.requests_for_pages()
    return before


def test_page_goes_on_after_a_kill(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        before = unload_for_next_run(browser, server)
        for _ in range(3):
            browser.kill_and_start_again()
            server.run("show", "/page#pushed")
            after = server.report("/page", "shown")
            check_that_page_went_on(before, after)
            # The page keeps its file, since the browser may be cut off again.
            assert len(browser.files("record")) == 1
        assert server.requests_for_pages() == []


def test_page_goes_on_with_a_lost_webgl_context_if_the_graphics_card_is_gone(binary):
    pages = {
        "/page": {
            "more": """
                const context = document.createElement("canvas").getContext("webgl");
                const events = [];
                context.canvas.addEventListener("webglcontextlost", ({ type }) => events.push(type));
                window.describe_worker = () => ({
                    webgl: { is_lost: context.isContextLost(), error: context.getError(), events },
                });
            """
        }
    }
    has_context = {"is_lost": False, "error": 0, "events": []}
    lost_context = {"is_lost": True, "error": 0x9242, "events": ["webglcontextlost"]}
    # Only the EGL of Linux can be told that there is no graphics driver.
    without_graphics_driver = {"__EGL_VENDOR_LIBRARY_FILENAMES": "/nonexistent"}
    for environment, expected in (({}, has_context), (without_graphics_driver, lost_context)):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = unload_for_next_run(browser, server)
            assert before["webgl"] == has_context, before
            browser.kill()
            browser.forget_that_it_was_killed()
            browser.start(environment=environment)
            server.run("show", "/page#pushed")
            after = server.report("/page", "shown")
            check_that_page_went_on(before, after)
            assert after["webgl"] == expected, after
            assert server.requests_for_pages() == []


def test_older_page_stays_gone_if_a_power_failure_brings_its_files_back(binary):
    sends_message = """
        document.addEventListener("visibilitychange", () => {
            if (!document.hidden)
                new BroadcastChannel("news").postMessage("back");
        });
    """
    with running_browser(binary, "/page", pages={"/page": {"more": sends_message}}) as (browser, server):
        before = unload_for_next_run(browser, server)
        # A power failure can undo that a file was removed or renamed, but not what was written to it before.
        links = [(file, browser.saved_pages.parent / file.name) for file in browser.files("*")]
        for file, link in links:
            os.link(file, link)
        server.run("show", "/page#pushed")
        check_that_page_went_on(before, server.report("/page", "shown"))
        wait_until(lambda: not browser.files("*"), "the files are gone")
        browser.kill()
        for file, link in links:
            link.replace(file)
        browser.start()
        server.run("show", "/page#pushed")
        assert server.report("/page", "loaded")["life"] != before["life"]


def test_page_that_cannot_come_back_after_a_kill_is_loaded_again(binary):
    def damage_page(browser):
        damage(*browser.files())

    def damage_record(browser):
        damage(*browser.files("record"))

    def remove_page(browser):
        browser.files()[0].unlink()

    def remove_record(browser):
        browser.files("record")[0].unlink()

    def nothing(browser):
        pass

    pages = {"/page": {}, "/writes-database": WRITES_DATABASE, "/secret": {"headers": [("Cache-Control", "no-store")]}}
    another_build = {"LADYBIRD_COMMIT_FOR_TESTING": "another"}
    for change, environment, other_page in (
        (damage_page, None, None),
        (damage_record, None, None),
        (remove_page, None, None),
        (remove_record, None, None),
        (nothing, another_build, None),
        (nothing, None, "/writes-database"),
    ):
        case = (change.__name__, environment, other_page)
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            unload_for_next_run(browser, server)
            if other_page:
                server.run("open", other_page)
                server.report(other_page, "stored")
            (page,) = browser.files()
            browser.kill()
            server.requests_for_pages()
            change(browser)
            browser.start(environment=environment)
            after = server.report("/page", "loaded")
            # NB: The response can come from the HTTP cache.
            assert (after["turn"], after["counter"]) == (1, 2), (case, after)
            assert page not in browser.files(), case


def check_that_page_goes_on_in_the_same_run_only(browser, server, before):
    server.requests_for_pages()
    assert server.run("unload", "/page#pushed") is True
    assert browser.files("record") == []
    server.run("show", "/page#pushed")
    check_that_page_went_on(before, server.report("/page", "shown"))

    assert server.run("unload", "/page#pushed") is True
    server.run("pin", "/page#pushed")
    browser.wait_for_session("/page#pushed", "pinned")
    assert server.requests_for_pages() == []
    browser.kill()
    assert len(browser.files()) == 1
    browser.start()
    assert server.report("/page", "loaded")["turn"] == 1
    assert browser.files() == []


def test_page_that_may_not_be_stored_goes_on_in_the_same_run_only(binary):
    pages = {"/page": {"headers": [("Cache-Control", "private, no-store")]}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        check_that_page_goes_on_in_the_same_run_only(browser, server, server.report("/page", "loaded"))


# Leaves the page alone in its process, which it has to be to be saved.
def open_page_by_script_of(opener, browser, server, more=""):
    # The window can be shown only after the page has begun to run. If a later run loads the page again, nobody shows it.
    waits_until_it_is_shown = """
        if (performance.getEntriesByType("navigation")[0].type === "navigate")
            await until_it_is_shown();
    """
    server.add_page("/page", more=waits_until_it_is_shown + more)
    server.add_page("/opener", contents=opener)
    browser.start("/opener", options=["--allow-popups"])
    before = server.report("/page", "loaded")
    server.run("close", "/opener")
    return before


def test_page_that_a_sandboxed_frame_opened_goes_on_in_the_same_run_only(binary):
    opener = """<!doctype html>
        <iframe sandbox="allow-scripts allow-same-origin allow-popups"
                srcdoc="<script>open('/page', '_blank', 'noopener')</script>"></iframe>
    """
    with running_browser(binary, pages={}) as (browser, server):
        before = open_page_by_script_of(opener, browser, server)
        check_that_page_goes_on_in_the_same_run_only(browser, server, before)


def test_page_in_a_popup_goes_on(binary):
    opener = "<!doctype html><script>open('/page', '_blank', 'popup')</script>"
    with running_browser(binary, pages={}) as (browser, server):
        before = open_page_by_script_of(opener, browser, server)
        assert before["is_popup"] is True, before
        assert server.run("unload", "/page#pushed") is True
        server.run("show", "/page#pushed")
        check_that_page_went_on(before, server.report("/page", "shown"))


def test_page_may_still_close_its_tab_after_a_kill(binary):
    # The page has two history entries, so it may only do so because script opened the tab.
    opener = "<!doctype html><script>open('/page', '_blank', 'noopener')</script>"
    # The report that the page is shown has to get out first.
    closes_once_it_is_back = 'document.addEventListener("resume", () => setTimeout(close, 500));'
    with running_browser(binary, pages={"/other": {"contents": "<!doctype html>"}}) as (browser, server):
        before = open_page_by_script_of(opener, browser, server, more=closes_once_it_is_back)
        server.run("open", "/other")
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files("record")) == 1
        pin_unloaded_page(browser, server)
        browser.kill_and_start_again()
        server.run("show", "/page#pushed")
        check_that_page_went_on(before, server.report("/page", "shown"))
        server.run("wait_for_tabs", None, paths=["/other"])


def test_page_with_a_frame_that_may_not_be_stored_goes_on_in_the_same_run_only(binary):
    # The browser knows the headers of a frame only until the page comes from its file.
    pages = {
        "/page": {
            "more": """
            const frame = document.createElement("iframe");
            frame.src = "/secret";
            await new Promise(resolve => {
                frame.onload = resolve;
                document.body.append(frame);
            });
        """
        },
        "/secret": {"contents": "a secret", "headers": [("Cache-Control", "no-store")]},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        for _ in range(2):
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == 1
            assert browser.files("record") == []
            server.run("show", "/page#pushed")
            after = server.report("/page", "shown")
            assert after["life"] == before["life"], after


def test_hidden_page_goes_on_after_a_kill(binary):
    pages = {"/page": {}, "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("open", "/other")
        server.report("/other", "loaded")
        browser.wait_for_record()
        # The page went on all the time.
        server.run("show", "/page#pushed")
        assert server.report("/page", "shown")["heard"] == ["hidden", "freeze", "resume", "visible"]
        browser.wait_for_session("/page#pushed", "tab_ordinal = active_tab_index")
        server.requests_for_pages()
        browser.kill()
        browser.start()
        check_that_page_went_on(before, server.report("/page", "shown"))
        assert "/page" not in server.requests_for_pages()


def test_user_input_ends_the_file_of_a_page(binary):
    # The second one is an edit that no input event of the browser comes before, as with an undo from its menu.
    for steps in ('internals.sendTextThroughUIProcess("!")', 'internals.sendText(field, "!")'):
        types_when_shown = f"""
            document.addEventListener("visibilitychange", () => {{
                if (document.visibilityState === "visible")
                    {steps};
            }});
            field.oninput = () => tell("typed");
        """
        pages = {"/page": {"more": types_when_shown}, "/other": {"types_text": False}}
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            server.report("/page", "loaded")
            server.run("open", "/other")
            server.report("/other", "loaded")
            browser.wait_for_record()
            (page,) = browser.files("record")
            server.run("show", "/page#pushed")
            # The input can arrive before the page has drawn its first frames.
            reports = [server.reports.get(timeout=TIMEOUT) for _ in range(2)]
            assert sorted(report["why"] for report in reports) == ["shown", "typed"], reports
            assert {report["path"] for report in reports} == {"/page"}, reports
            typed = next(report["text"] for report in reports if report["why"] == "typed")
            assert typed == "typed by the user!", reports
            # An older page could undo what the user does from here on.
            is_gone = functools.partial(lambda page: page not in browser.files("record"), page)
            wait_until(is_gone, "the file of the page is gone")


def test_file_of_a_page_goes_once_the_page_cannot_be_saved_any_more(binary):
    def quit(browser, server, page):
        # An extension knows of a pinned tab from the start of the next run on.
        server.run("pin", "/page#pushed")
        browser.wait_for_session("/page#pushed", "pinned")
        browser.stop()
        assert page not in browser.files()
        browser.start()

    def unload(browser, server, page):
        assert server.run("unload", "/page#pushed") is True
        assert page not in browser.files()

    changes_when_saved_again = f"""
        let times = 0;
        document.addEventListener("freeze", () => {{
            if (++times === 2) {{
                {HOLDS_WHAT_NO_FILE_HAS}
            }}
        }});
    """
    for leave in (quit, unload):
        pages = {"/page": {"more": changes_when_saved_again, "types_text": False}, "/other": {"types_text": False}}
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            life_before = server.report("/page", "loaded")["life"]
            server.run("open", "/other")
            server.report("/other", "loaded")
            browser.wait_for_record()
            (page,) = browser.files()
            leave(browser, server, page)
            server.run("show", "/page#pushed")
            # NB: A tab that is shown while its page loads says so before the page has loaded.
            while (report := server.reports.get(timeout=TIMEOUT))["path"] != "/page" or report["life"] == life_before:
                pass
            assert report["turn"] == 1, (leave.__name__, report)


HANGS_AT_THE_QUIT = """
    document.addEventListener("freeze", () => {
        const request = new XMLHttpRequest();
        request.open("GET", "/browser-quits", false);
        request.send();
        while (request.responseText === "yes");
    });
"""


def test_older_pages_come_back_if_a_quit_has_no_time_for_newer_ones(binary):
    paths = [f"/page{number}" for number in range(6)]
    pages = {path: {"more": HANGS_AT_THE_QUIT, "types_text": False} for path in paths}
    pages["/last"] = {"types_text": False}
    with running_browser(binary, pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        never_stored = [("Cache-Control", "no-store")]
        server.add_page("/browser-quits", contents="no", headers=never_stored)
        browser.start(paths[0])
        lives = {}
        for path in pages:
            if path != paths[0]:
                server.run("open", path)
            lives[path] = server.wait_for_report(path, "loaded")["life"]
            # An extension knows of a pinned tab from the start of the next run on.
            server.run("pin", f"{path}#pushed")
            browser.wait_for_session(f"{path}#pushed", "pinned")
        wait_until(lambda: len(browser.files("record")) == len(paths), "the hidden pages have their copies")
        copies = browser.files("record")
        server.requests_for_pages()
        server.add_page("/browser-quits", contents="yes", headers=never_stored)
        browser.stop()
        # The browser saves four pages at a time, and those that hang leave no time for the others. The one without a copy
        # was the first.
        assert server.requests_for_pages() == ["/browser-quits"] * 4
        assert len(browser.files("record")) == len(pages) and set(copies) < set(browser.files("record"))
        server.add_page("/browser-quits", contents="no", headers=never_stored)
        server.lives_that_reported()
        browser.start()
        for path in pages:
            server.run("show", f"{path}#pushed")
            while (report := server.reports.get(timeout=TIMEOUT))["path"] != path:
                pass
            assert report["life"] == lives[path], (path, report)
        assert not {*pages} & {*server.requests_for_pages()}


def test_older_page_does_not_come_back_beside_the_newer_data_that_it_wrote(binary):
    writes_once = f"""
        let number = 0;
        window.describe_worker = () => ({{ number, stored_number: Number(localStorage.getItem("number")) }});
        document.addEventListener("resume", () => {{
            if (number)
                return;
            localStorage.setItem("number", ++number);
            tell("wrote");
        }});
        {HANGS_AT_THE_QUIT}
    """
    pages = {"/page": {"more": writes_once, "types_text": False}, "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        never_stored = [("Cache-Control", "no-store")]
        server.add_page("/browser-quits", contents="no", headers=never_stored)
        before = hide_page_and_wait_for_its_copy(browser, server)
        server.wait_for_report("/page", "wrote")
        browser.wait_for_session("/page#pushed", "pinned")
        server.add_page("/browser-quits", contents="yes", headers=never_stored)
        browser.stop()
        server.add_page("/browser-quits", contents="no", headers=never_stored)
        server.lives_that_reported()
        browser.start()
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "loaded")
        assert after["life"] != before["life"] and (after["number"], after["stored_number"]) == (0, 1), (before, after)


def test_file_of_a_hidden_page_goes_when_the_page_writes_what_others_can_see(binary):
    for write in (
        'caches.open("box")',
        'navigator.storage.getDirectory().then(directory => directory.getFileHandle("file", { create: true }))',
    ):
        writes_in_worker = 'new Promise(resolve => { worker.onmessage = resolve; worker.postMessage("write"); })'
        for write_in_page in (write, writes_in_worker):
            writes_once_it_is_saved = f"""
                window.worker = new Worker("/worker.js");
                document.addEventListener("resume", () => {write_in_page}.then(() => tell("wrote")));
            """
            pages = {
                "/page": {"more": writes_once_it_is_saved},
                "/worker.js": {
                    "contents": f'onmessage = () => {write}.then(() => postMessage("wrote"));',
                    "content_type": "text/javascript",
                },
                "/other": {"types_text": False},
            }
            with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (
                browser,
                server,
            ):
                server.report("/page", "loaded")
                server.run("open", "/other")
                server.report("/other", "loaded")
                assert server.wait_for_report("/page", "wrote")["heard"] == ["hidden", "freeze", "resume"]
                # The page went on while its file was still being written.
                wait_until(
                    lambda: browser.files() == browser.files("record") == [], f"the file is gone after {write_in_page}"
                )


def wait_until_copy_is_gone_since_page_went_on(browser, how):
    reasons = ("/page#pushed is not saved: the page went on", "/page#pushed is gone: ")
    wait_until(lambda: any(reason in browser.log.read_text() for reason in reasons), f"the copy goes after {how}")
    wait_until(lambda: browser.files() == browser.files("record") == [], f"the copy is gone after {how}")


def test_file_of_a_hidden_page_goes_when_the_page_sends_something_to_its_server(binary):
    orders = 'fetch("/orders", { method: "POST", body: 1 });'
    socket = """
        const socket = new WebSocket(`ws://${location.host}/numbers?0`);
        await new Promise(resolve => socket.onopen = resolve);
        socket.onclose = () => {};
    """
    worker = f"new Worker(URL.createObjectURL(new Blob([`onmessage = () => {{ {orders.replace('/orders', '${location.origin}/orders')} }}`])))"
    for prepares, sends in (
        ("", orders),
        ("", 'navigator.sendBeacon("/orders", 1);'),
        (f"const worker = {worker};", "worker.postMessage(1);"),
        (socket, "socket.send(1);"),
    ):
        pages = {
            "/page": {"more": f'{prepares} document.addEventListener("resume", () => {{ {sends} tell("sent"); }});'},
            "/other": {"types_text": False},
        }
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            server.report("/page", "loaded")
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            server.wait_for_report("/page", "sent")
            wait_until_copy_is_gone_since_page_went_on(browser, sends)


def hide_page_and_wait_for_its_copy(browser, server):
    before = server.report("/page", "loaded")
    # An extension knows of a pinned tab from the start of the next run on.
    server.run("pin", "/page#pushed")
    server.run("open", "/other")
    server.wait_for_report("/other", "loaded")
    browser.wait_for_record()
    return before


def kill_and_get_page_back(browser, server, before, *reasons_to_report):
    browser.wait_for_session("/page#pushed", "pinned")
    server.lives_that_reported()
    browser.kill()
    browser.start()
    server.run("show", "/page#pushed")
    reports = {}
    while not reports.keys() >= {"shown", *reasons_to_report}:
        report = server.reports.get(timeout=TIMEOUT)
        if report["path"] == "/page":
            assert (report["life"], report["text"]) == (before["life"], "typed by the user!"), report
            reports[report["why"]] = report
    return reports["shown"]


# A kill would lose what the user typed if the copy went for each thing that goes on.
def test_hidden_page_with_typed_text_keeps_its_copy(binary):
    hears_of_cookies = 'cookieStore.addEventListener("change", () => tell("heard"));'
    hears_of_storage = 'addEventListener("storage", () => tell("heard"));'
    on_resume = 'document.addEventListener("resume", act);'
    sets_item = 'localStorage.setItem("key", String(Math.random()));'
    for listens, acts, when in (
        (hears_of_cookies, 'fetch("/sets-cookie");', on_resume),
        (hears_of_cookies, "document.cookie = `key=${Math.random()}`;", on_resume),
        (hears_of_storage, sets_item, on_resume),
        (hears_of_storage, sets_item, "setInterval(act, 200);"),
        ("", 'new BroadcastChannel("news").postMessage(1);', on_resume),
        ("", 'caches.open("box");', on_resume),
    ):
        pages = {
            "/page": {"more": f"{listens} const act = () => {{ {acts} }}; {when} {USER_TYPED['more']}"},
            "/other": {"types_text": False},
            "/sets-cookie": {"contents": "yes", "headers": [("Set-Cookie", "key=value; Max-Age=3600")]},
        }
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            before = hide_page_and_wait_for_its_copy(browser, server)
            # The record is written again a second after something came to it.
            time.sleep(3)
            assert browser.files("record"), (acts, when)
            kill_and_get_page_back(browser, server, before, *(["heard"] if listens else []))


def test_copy_with_typed_text_is_renewed_once_the_page_did_something(binary):
    for listens, acts in (
        ("", 'localStorage.setItem("number", number);'),
        ('addEventListener("storage", () => {});', 'localStorage.setItem("number", number);'),
        ("", 'fetch("/orders", { method: "POST", body: number });'),
        ("", "document.cookie = `number=${number}`;"),
        (HOLDS_DATABASE_AND_CHANNEL, WRITES_TO_DATABASE),
        ('const worker = new Worker("/worker.js");', "worker.postMessage(number);"),
    ):
        # A page that came back from before it did so would do it once more.
        acts_once = f"""
            {listens}
            let number = 0;
            window.describe_worker = () => ({{ number }});
            document.addEventListener("resume", () => {{
                if (number)
                    return;
                ++number;
                {acts}
            }});
            {USER_TYPED["more"]}
        """
        worker = f"onmessage = async ({{ data: number }}) => {{ {HOLDS_DATABASE_AND_CHANNEL} {WRITES_TO_DATABASE} }};"
        pages = {
            "/page": {"more": acts_once},
            "/worker.js": {"contents": worker.replace("window.", "self."), "content_type": "text/javascript"},
            "/other": {"types_text": False},
        }
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            before = hide_page_and_wait_for_its_copy(browser, server)
            (older,) = browser.files("record")

            def is_renewed(older=older):
                records = browser.files("record")
                assert records, "there was a moment without a copy"
                return older not in records

            wait_until(is_renewed, "a newer copy takes the place of the older one")
            assert kill_and_get_page_back(browser, server, before)["number"] == 1
            assert server.orders == ([1] if "/orders" in acts else [])


def test_copy_with_typed_text_is_not_renewed_while_the_page_only_reads(binary):
    reads = """
        document.addEventListener("resume", () => {
            for (const mode of ["readonly", "readwrite"])
                database.transaction("store of version 1", mode).objectStore("store of version 1").get("number");
        });
    """
    pages = {
        "/page": {"more": HOLDS_DATABASE_AND_CHANNEL + reads + USER_TYPED["more"]},
        "/other": {"types_text": False},
    }
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        hide_page_and_wait_for_its_copy(browser, server)
        copy = browser.files("record")
        # A page that did something has a newer one by then.
        time.sleep(25)
        assert set(copy) <= set(browser.files("record"))


# The only file is that of the page beside it.
NEVER_SAVED = {"more": HOLDS_WHAT_NO_FILE_HAS, "types_text": False}


def test_copy_with_typed_text_goes_once_the_user_sees_what_the_page_does(binary):
    writes = 'localStorage.setItem("number", number);'
    for prepares, acts in (
        ("", 'fetch("/orders", { method: "POST", body: number });'),
        ("", writes),
        ('addEventListener("storage", () => {});', writes),
        ("", 'new BroadcastChannel("news").postMessage(number);'),
    ):
        for hides_it_again in (False, True):
            # A page that came back from before it did so would do it once more.
            acts_once = f"""
                {prepares}
                let number = 0, was_hidden = false;
                window.describe_worker = () => ({{ number }});
                document.addEventListener("visibilitychange", () => {{
                    was_hidden ||= document.hidden;
                    if (document.hidden || !was_hidden || number)
                        return;
                    ++number;
                    {acts}
                    tell("acted");
                }});
                {USER_TYPED["more"]}
            """
            pages = {"/page": {"more": acts_once}, "/other": NEVER_SAVED}
            with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (
                browser,
                server,
            ):
                before = hide_page_and_wait_for_its_copy(browser, server)
                server.run("show", "/page#pushed")
                server.wait_for_report("/page", "acted")
                wait_until(lambda: browser.files() == browser.files("record") == [], f"the copy is gone after {acts}")
                if hides_it_again:
                    server.run("show", "/other#pushed")
                    browser.wait_for_record()
                    assert kill_and_get_page_back(browser, server, before)["number"] == 1
                else:
                    browser.wait_for_session("/page#pushed", "pinned")
                    browser.kill()
                    server.lives_that_reported()
                    browser.start()
                    server.run("show", "/page#pushed")
                    after = server.wait_for_report("/page", "loaded")
                    assert (after["life"] != before["life"], after["number"]) == (True, 0), (before, after)
                assert server.orders == ([1] if "/orders" in acts else [])


def test_copy_with_typed_text_stays_while_the_user_only_looks_at_the_page(binary):
    pages = {"/page": USER_TYPED, "/other": NEVER_SAVED}
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        before = hide_page_and_wait_for_its_copy(browser, server)
        copy = browser.files("record")
        server.run("show", "/page#pushed")
        server.wait_for_report("/page", "shown")
        time.sleep(3)
        assert browser.files("record") == copy
        kill_and_get_page_back(browser, server, before)


def test_copy_with_typed_text_does_not_get_old(binary):
    pages = {"/page": USER_TYPED, "/other": {"types_text": False}}
    with running_browser(binary, pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        browser.start("/page", environment={"LADYBIRD_SECONDS_BETWEEN_PAGE_SAVES_FOR_TESTING": "1"})
        before = hide_page_and_wait_for_its_copy(browser, server)
        (older,) = browser.files("record")
        wait_until(lambda: older not in browser.files("record"), "a newer copy takes the place of the older one")
        kill_and_get_page_back(browser, server, before)


def test_older_copy_with_typed_text_stays_if_there_can_be_no_newer_one(binary):
    writes_and_changes = f"""
        document.addEventListener("resume", () => {{
            localStorage.setItem("key", "value");
            {HOLDS_WHAT_NO_FILE_HAS}
        }}, {{ once: true }});
        {USER_TYPED["more"]}
    """
    pages = {"/page": {"more": writes_and_changes}, "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        before = hide_page_and_wait_for_its_copy(browser, server)
        records = browser.files("record")
        wait_until(lambda: "/page#pushed is not saved: " in browser.log.read_text(), "the newer copy is refused")
        assert browser.files("record") == records
        kill_and_get_page_back(browser, server, before)


def test_copy_of_a_hidden_page_goes_for_what_it_can_not_be_told(binary):
    makes_file = """navigator.storage.getDirectory()
        .then(directory => directory.getFileHandle("file", { create: true }));"""
    gets_port = """navigator.serviceWorker.getRegistration()
        .then(registration => registration.active.postMessage("give"));"""
    sets_cookie = "document.cookie = `key=${Math.random()}`;"
    registers = """
        navigator.serviceWorker.onmessage = () => {};
        await navigator.serviceWorker.register("/worker.js");
        await navigator.serviceWorker.ready;
    """
    hears_of_cookies = 'cookieStore.addEventListener("change", () => {});'
    for prepares, acts, user_typed in (
        ("", makes_file, True),
        (registers, gets_port, True),
        # A page that has nothing to lose is loaded again.
        (hears_of_cookies, sets_cookie, False),
        ("", sets_cookie, False),
        (HOLDS_DATABASE_AND_CHANNEL, WRITES_TO_DATABASE, False),
    ):
        more = f"""
            {prepares}
            document.addEventListener("resume", () => {{ {acts} tell("acted"); }});
            {USER_TYPED["more"] if user_typed else ""}
        """
        pages = {
            "/page": {"more": more},
            "/worker.js": {
                "contents": "onmessage = ({ source }) => source.postMessage(1, [new MessageChannel().port1]);",
                "content_type": "text/javascript",
            },
            "/other": {"types_text": False},
        }
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            server.report("/page", "loaded")
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            server.wait_for_report("/page", "acted")
            wait_until_copy_is_gone_since_page_went_on(browser, acts)


def test_hidden_page_that_no_later_run_may_have_is_left_alone(binary):
    pages = {
        "/page": {"headers": [("Cache-Control", "no-store")]},
        "/other": {"types_text": False},
        "/last": {"types_text": False},
    }
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        server.report("/page", "loaded")
        for path in ("/other", "/last"):
            server.run("open", path)
            server.report(path, "loaded")
        # Both were hidden for as long by then, and the browser looks at all tabs at once.
        browser.wait_for_record()
        assert len(browser.files()) == 1
        server.run("show", "/page#pushed")
        assert server.report("/page", "shown")["heard"] == ["hidden", "visible"]


def unload_and_act_meanwhile(browser, server, act):
    """Has something happen once the browser gets the file of the page, which takes a while if the page is large."""
    files = browser.files()
    server.commands.put({"name": "unload", "path": "/page#pushed"})
    wait_until(lambda: any(file.stat().st_size for file in browser.files() if file not in files), "a file is written")
    act()
    assert server.answers.get(timeout=TIMEOUT) is True
    assert len(browser.files()) == 1


def test_older_copy_of_a_page_does_not_stand_in_the_way_of_a_newer_one(binary):
    has_blob_url = """
        const url = URL.createObjectURL(new Blob(["text"]));
        localStorage.setItem("url", url);
        document.addEventListener("resume", () => fetch(url).catch(() => tell("reacted")));
    """
    has_worker_that_claims = """
        await navigator.serviceWorker.register("/worker.js");
        const { active } = await navigator.serviceWorker.ready;
    """
    for reacts, prepares, acts in (
        ('addEventListener("storage", () => tell("reacted"));', "", 'localStorage.setItem("key", "value");'),
        (has_blob_url, "", 'URL.revokeObjectURL(localStorage.getItem("url")); await cookieStore.getAll();'),
        (
            'navigator.serviceWorker.addEventListener("controllerchange", () => tell("reacted"));',
            has_worker_that_claims,
            """
                const is_claimed = new Promise(resolve => navigator.serviceWorker.oncontrollerchange = resolve);
                active.postMessage("claim");
                await is_claimed;
            """,
        ),
    ):
        acts_when_told = f'{prepares} fetch("/act").then(async () => {{ {acts} tell("acted"); }});'
        pages = {
            "/page": {"more": MANY_OBJECTS + reacts},
            "/acts": {"more": acts_when_told, "types_text": False},
            "/worker.js": {
                "contents": "onmessage = event => event.waitUntil(clients.claim());",
                "content_type": "text/javascript",
            },
        }
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            before = server.report("/page", "loaded")
            server.run("open", "/acts")
            server.wait_for_report("/acts", "loaded")
            browser.wait_for_record()
            unload_and_act_meanwhile(browser, server, lambda: server.permissions_to_act.put(None))
            server.wait_for_report("/acts", "acted")
            server.run("show", "/page#pushed")
            assert server.wait_for_report("/page", "reacted")["life"] == before["life"], acts


def test_hidden_page_is_saved_again_after_a_while(binary):
    pages = {"/page": {}, "/other": {"types_text": False}}
    with running_browser(binary, pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        browser.start("/page", environment={"LADYBIRD_SECONDS_BETWEEN_PAGE_SAVES_FOR_TESTING": "20"})
        server.report("/page", "loaded")
        server.run("open", "/other")
        server.report("/other", "loaded")
        browser.wait_for_record()
        time_of_first = time.monotonic()
        first = browser.files()
        server.run("show", "/page#pushed")
        server.report("/page", "shown")
        assert browser.files() == first
        server.run("show", "/other#pushed")
        server.report("/other", "shown")
        wait_until(lambda: len(browser.files("record")) == 1 and browser.files() != first, "the page is saved again")
        assert time.monotonic() - time_of_first > 15


WAITS_FOR_AN_ANSWER = {"more": 'new Image().src = "/act";'}


def test_hidden_page_that_is_busy_is_saved_later(binary):
    pages = {"/page": WAITS_FOR_AN_ANSWER, "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        server.report("/page", "loaded")
        server.run("open", "/other")
        server.report("/other", "loaded")
        wait_until(lambda: "/page#pushed is not saved: " in browser.log.read_text(), "the busy page is refused")
        assert not browser.files()
        server.permissions_to_act.put(True)
        browser.wait_for_record()


def test_tab_of_a_busy_page_is_unloaded_later(binary):
    pages = {"/page": {**WAITS_FOR_AN_ANSWER, "types_text": False}, "/other": {"types_text": False}}
    with running_browser(binary, pages=pages) as (browser, server):
        tabs = json.loads((browser.profile / "config" / "Settings.json").read_text()).get("tabs", {})
        browser.change_settings(tabs={**tabs, "discardHiddenTabsAfterMinutes": 1})
        browser.start("/page")
        before = server.report("/page", "loaded")
        server.run("open", "/other")
        server.report("/other", "loaded")

        def is_unloaded():
            return server.run("describe", "/page#pushed")["discarded"]

        def discards():
            return re.findall(r"Discarding tab \S+/page#pushed", browser.log.read_text())

        wait_until(lambda: len(discards()) > 1, "the browser tried to unload the tab twice", timeout=2 * TIMEOUT)
        assert not is_unloaded()
        server.permissions_to_act.put(True)
        wait_until(is_unloaded, "the tab is unloaded")
        server.run("show", "/page#pushed")
        assert server.report("/page", "shown")["life"] == before["life"]


def test_tab_in_which_the_user_typed_is_not_unloaded_by_itself(binary):
    pages = {"/typed": USER_TYPED, "/page": {"types_text": False}, "/other": {"types_text": False}}
    with running_browser(binary, pages=pages) as (browser, server):
        tabs = json.loads((browser.profile / "config" / "Settings.json").read_text()).get("tabs", {})
        browser.change_settings(tabs={**tabs, "discardHiddenTabsAfterMinutes": 1})
        browser.start("/typed")
        server.report("/typed", "loaded")
        for path in ("/page", "/other"):
            server.run("open", path)
            server.wait_for_report(path, "loaded")

        def is_unloaded(path):
            return server.run("describe", f"{path}#pushed")["discarded"]

        wait_until(lambda: is_unloaded("/page"), "the other tab is unloaded", timeout=2 * TIMEOUT)
        assert not is_unloaded("/typed")
        assert server.run("unload", "/typed#pushed") is True


def test_files_make_room_for_each_other(binary):
    pages = {path: {"types_text": False} for path in ("/page", "/hidden", "/last", "/later")}
    # A hidden page like the first one gets no file.
    pages |= {"/typed": USER_TYPED, "/first": {"headers": [("Cache-Control", "no-store")]}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        (page,) = browser.files()
        size = page.stat().st_size
        browser.stop()
        browser.use_new_profile(browser.profile.with_name("other-profile"))

        # There is room for two files.
        browser.start("/first", environment={"LADYBIRD_SAVED_PAGES_SIZE_FOR_TESTING": str(size * 5 // 2)})
        server.report("/first", "loaded")

        def unload(path):
            files = set(browser.files())
            server.run("open", path)
            while server.reports.get(timeout=TIMEOUT)["path"] != path:
                pass
            is_unloaded = server.run("unload", f"{path}#pushed")
            return is_unloaded, set(browser.files()) - files

        is_unloaded, (only_copy,) = unload("/page")
        assert is_unloaded
        server.run("open", "/hidden")
        server.report("/hidden", "loaded")
        server.run("show", "/first#pushed")
        wait_until(lambda: len(browser.files("record")) == 2, "the hidden page is saved")
        (copy_of_living_page,) = set(browser.files()) - {only_copy}

        # The newer copy goes first, since its page is still there.
        is_unloaded, (last,) = unload("/last")
        assert is_unloaded
        assert set(browser.files()) == {only_copy, last}, copy_of_living_page

        is_unloaded, (typed,) = unload("/typed")
        assert is_unloaded
        assert set(browser.files()) == {last, typed}
        is_unloaded, (later,) = unload("/later")
        assert is_unloaded
        assert set(browser.files()) == {typed, later}

        # A page whose file went is loaded again, and the others go on.
        server.requests_for_pages()
        server.lives_that_reported()
        server.run("show", "/page#pushed")
        while (report := server.reports.get(timeout=TIMEOUT))["path"] != "/page":
            pass
        assert report["turn"] == 1, report
        assert server.requests_for_pages() == ["/page"]

        # What the user typed makes no room for others.
        assert server.run("unload", "/page#pushed") is True
        assert typed in browser.files() and later not in browser.files()
        server.run("show", "/typed#pushed")
        while (report := server.reports.get(timeout=TIMEOUT))["path"] != "/typed":
            pass
        assert report["text"] == "typed by the user!", report
        assert server.requests_for_pages() == []


def test_page_that_has_no_room_is_not_saved(binary):
    with running_browser(binary, pages={"/page": USER_TYPED}) as (browser, server):
        browser.start("/page", environment={"LADYBIRD_SAVED_PAGES_SIZE_FOR_TESTING": "1000"})
        server.report("/page", "loaded")
        # The tab stays, since the user would lose what they typed.
        assert server.run("unload", "/page#pushed") is False
        assert browser.files() == []
        assert "is not saved: TooLarge" in browser.log.read_text(errors="replace")
        server.run("show", "/page#pushed")
        assert server.report("/page", "shown")["text"] == "typed by the user!"


def test_page_whose_login_ended_with_the_session_is_loaded_again(binary):
    for cookie, restores_session, comes_back in (
        ("login=1; HttpOnly", False, False),
        ("login=1; HttpOnly", True, True),
        ("login=1; HttpOnly; Max-Age=1000", False, True),
    ):
        with running_browser(binary, "/page", pages={"/page": {"headers": [("Set-Cookie", cookie)]}}) as (
            browser,
            server,
        ):
            before = unload_for_next_run(browser, server)
            browser.kill()
            browser.change_settings(restorePreviousSession=restores_session)
            browser.start()
            server.run("show", "/page#pushed")
            after = server.reports.get(timeout=TIMEOUT)
            assert (after["life"] == before["life"]) is comes_back, (cookie, restores_session, after)


def test_page_whose_login_at_another_host_of_its_site_ended_is_loaded_again(binary):
    log_in = """
        fetch(`http://api.site.localhost:${location.port}/login`, { mode: "no-cors", credentials: "include" })
            .then(() => tell("logged in"));
    """
    pages = {"/page": {"more": log_in}, "/login": {"headers": [("Set-Cookie", "login=1; HttpOnly")]}}
    with running_browser(binary, pages=pages) as (browser, server):
        browser.change_settings(restorePreviousSession=False)
        page = f"http://app.site.localhost:{server.server_port}/page"
        browser.start(page)
        reports = {(report := server.reports.get(timeout=TIMEOUT))["why"]: report for _ in range(2)}
        assert reports.keys() == {"loaded", "logged in"}
        assert server.run("unload", f"{page}#pushed") is True
        assert len(browser.files("record")) == 1
        server.run("pin", f"{page}#pushed")
        browser.wait_for_session(f"{page}#pushed", "pinned")
        browser.kill()
        browser.start()
        server.run("show", f"{page}#pushed")
        assert server.reports.get(timeout=TIMEOUT)["life"] != reports["loaded"]["life"]


def test_page_whose_shared_worker_knew_a_login_that_ended_is_loaded_again(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        server.add_page("/login", headers=[("Set-Cookie", "login=1; HttpOnly")], types_text=False)
        # The first page was saved before the login, but its worker was not.
        assert server.run("unload", "/page#pushed") is True
        server.run("open", "/login")
        server.report("/login", "loaded")
        assert server.run("unload", "/other#pushed") is True
        wait_until(lambda: browser.files("worker"), "the shared worker is saved")
        for path in before:
            server.run("pin", f"{path}#pushed")
            browser.wait_for_session(f"{path}#pushed", "pinned")
        browser.kill()
        browser.change_settings(restorePreviousSession=False)
        browser.start()
        reports = {}
        for path in before:
            server.run("show", f"{path}#pushed")
            while path not in reports:
                report = server.reports.get(timeout=TIMEOUT)
                reports.setdefault(report["path"], report)
            assert reports[path]["life"] != before[path]["life"], (before, reports)


# This page can't be saved, so it goes on for as long as a browser does that quits.
ACTS_UNTIL_THE_END = {
    "more": HOLDS_WHAT_NO_FILE_HAS
    + """
        document.addEventListener("freeze", async () => {
            for (let number = 1; ; ++number) {
                localStorage.setItem("number", number);
                await new Promise(resolve => setTimeout(resolve));
            }
        });
    """,
    "types_text": False,
}


def test_next_run_knows_what_others_did_while_the_browser_quit(binary):
    listens = 'addEventListener("storage", ({ newValue }) => last_number = newValue);'
    tells_later = """
        let last_number = null;
        window.describe_worker = () => ({ last_number, stored_number: localStorage.getItem("number") });
        document.addEventListener("resume", () => setTimeout(() => tell("later"), 500));
    """
    for more in (tells_later, tells_later + listens):
        with running_browser(binary, "/page", pages={"/page": {"more": more}, "/acts": ACTS_UNTIL_THE_END}) as (
            browser,
            server,
        ):
            before = unload_for_next_run(browser, server)
            server.run("open", "/acts")
            server.wait_for_report("/acts", "loaded")
            # The user does not come back to the page in the second run.
            for _ in range(2):
                browser.stop()
                assert len(browser.files("record")) == 1
                browser.start()
                server.wait_for_report("/acts", "loaded")
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "later")
            assert after["life"] == before["life"], after
            assert int(after["stored_number"]) > 0, after
            assert after["last_number"] == (after["stored_number"] if listens in more else None), after


COUNTS_WITHOUT_A_REST = {
    "more": HOLDS_WHAT_NO_FILE_HAS
    + """
        const channel = new BroadcastChannel("numbers");
        (async () => {
            for (let number = Number(localStorage.getItem("number")) + 1; ; ++number) {
                localStorage.setItem("number", number);
                channel.postMessage({ number, writer: life });
                document.cookie = `number=${number}; max-age=1000`;
                await new Promise(resolve => setTimeout(resolve));
            }
        })();
    """,
    "types_text": False,
}

HEARS_EACH_NUMBER = """
    const numbers = { storage: [], channel: [], cookie: [] };
    const writers = [];
    addEventListener("storage", ({ newValue }) => numbers.storage.push(Number(newValue)));
    cookieStore.addEventListener("change", ({ changed }) => numbers.cookie.push(...changed.map(({ value }) => Number(value))));
    new BroadcastChannel("numbers").onmessage = ({ data: { number, writer } }) => {
        numbers.channel.push(number);
        if (writers.at(-1)?.life !== writer)
            writers.push({ life: writer, first_number: number });
    };
    const ranges_of = numbers => {
        const ranges = [];
        for (const number of numbers) {
            if (ranges.at(-1)?.[1] === number - 1)
                ranges.at(-1)[1] = number;
            else
                ranges.push([number, number]);
        }
        return ranges;
    };
    window.describe_worker = () => ({
        ranges: Object.fromEntries(Object.entries(numbers).map(([kind, heard]) => [kind, ranges_of(heard)])),
        first_numbers_of_writers: writers.map(writer => writer.first_number),
    });
    document.addEventListener("resume", () => setTimeout(() => tell("later"), 300));
"""


def numbers_in(ranges):
    return [number for first, last in ranges for number in range(first, last + 1)]


def test_page_hears_everything_once_and_in_order_while_another_tab_never_rests(binary):
    listener = {"more": HEARS_EACH_NUMBER, "types_text": False}
    pages = {"/page": listener, "/awake": listener, "/counts": COUNTS_WITHOUT_A_REST}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        lives = {"/page": server.report("/page", "loaded")["life"]}
        server.run("open", "/awake")
        lives["/awake"] = server.wait_for_report("/awake", "loaded")["life"]
        server.run("pin", "/awake#pushed")
        server.run("open", "/counts")
        server.wait_for_report("/counts", "loaded")
        counts = {"storage": 0, "channel": 0, "cookie": 0}

        def check_what_pages_heard():
            page = server.wait_for_report("/page", "later")
            server.run("show", "/awake#pushed")
            awake = server.wait_for_report("/awake", "shown")
            server.run("show", "/counts#pushed")
            assert {"/page": page["life"], "/awake": awake["life"]} == lives
            for kind, count in counts.items():
                heard, heard_awake = (numbers_in(report["ranges"][kind]) for report in (page, awake))
                assert len(heard) > count, (kind, count, len(heard))
                counts[kind] = len(heard)
                assert heard == heard_awake[: len(heard)], (kind, page["ranges"][kind], awake["ranges"][kind])
                # What a page still posts or sets once a browser that quits has closed it reaches nobody, so there can be a gap
                # before the first number of the next run.
                gaps = [number for last, number in zip([0, *heard], heard) if number != last + 1]
                assert set(gaps) <= set(() if kind == "storage" else page["first_numbers_of_writers"]), (kind, gaps)

        for _ in range(3):
            assert server.run("unload", "/page#pushed") is True
            server.run("show", "/page#pushed")
            check_what_pages_heard()
        assert server.run("unload", "/page#pushed") is True
        pin_unloaded_page(browser, server)
        for _ in range(3):
            browser.stop()
            assert len(browser.files("record")) == 2
            browser.start()
            check_what_pages_heard()


def test_page_that_has_something_to_hear_goes_on_after_the_ui_crashed(binary):
    pages = {"/page": {"more": HEARS_OF_OTHERS}, "/teller": {"more": TELLS_OTHERS, "types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_and_tell(browser, server)
        assert browser.process
        browser.process.kill()
        browser.process.wait()
        browser.check_that_no_process_crashed()
        assert not browser.pid_file.exists(), "the browser did not end in order"
        browser.start()
        server.run("show", "/page#pushed")
        after = next_report(server, "/page", "heard")
        assert after["life"] == before["life"], after
        assert sorted(after["log"]) == sorted(what_teller_did(server)), after["log"]


def test_page_goes_on_after_a_quit(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        before = server.report("/page", "loaded")
        for _ in range(2):
            browser.stop()
            assert len(browser.files("record")) == 1
            browser.start()
            after = server.report("/page", "resumed")
            assert after["heard"] == ["freeze", "resume"], after
            assert (after["turn"], after["text"]) == (before["turn"] + 1, before["text"]), after
            before = after
        assert server.requests_for_pages() == ["/page"]


def test_page_on_its_way_back_goes_on_after_a_quit(binary):
    takes_long_to_be_saved = """
        document.addEventListener("freeze", () => {
            const end = performance.now() + 500;
            while (performance.now() < end);
        });
    """
    pages = {"/page": {"types_text": False}, "/other": {"more": takes_long_to_be_saved, "types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("open", "/other")
        server.report("/other", "loaded")
        for path in pages:
            browser.wait_for_session(f"{path}#pushed", "1")
        assert server.run("unload", "/page#pushed") is True
        server.commands.put({"name": "show", "path": "/page#pushed"})
        wait_until(lambda: not browser.files("record"), "the page is on its way back", interval=0.001)
        # The other page is still being saved when this one is back.
        browser.stop()
        server.lives_that_reported()
        browser.start()
        while (report := server.reports.get(timeout=TIMEOUT))["path"] != "/page":
            pass
        assert report["life"] == before["life"], (before, report)
        assert server.requests_for_pages() == ["/page", "/other"]


def test_closed_tab_leaves_no_page(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files("record")) == 1
        server.run("close", "/page#pushed")
        wait_until(lambda: not browser.files() and not browser.files("record"), "the files are gone")


def test_closed_tab_whose_page_came_back_leaves_no_page(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        server.run("show", "/page#pushed")
        server.report("/page", "shown")
        # The page is still there for the next run, in case the browser is cut off.
        wait_until(lambda: browser.files("record"), "the page is back")
        server.run("close", "/page#pushed")
        wait_until(lambda: not browser.files() and not browser.files("record"), "the files are gone")


def test_page_that_hangs_does_not_keep_the_browser_from_quitting(binary):
    hangs = 'document.addEventListener("freeze", () => { for (;;); });'
    with running_browser(binary, "/page", pages={"/page": {"more": hangs}}) as (browser, server):
        server.report("/page", "loaded")
        start = time.monotonic()
        browser.stop()
        # The page gets three seconds.
        assert time.monotonic() - start < 10
        assert browser.files() == []
        browser.start()
        assert server.report("/page", "loaded")["turn"] == 1


def test_hub_that_hangs_does_not_keep_the_browser_from_quitting(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        server.report("/page", "loaded")
        hub = int(browser.pid_file.read_text())
        os.kill(hub, signal.SIGSTOP)
        try:
            assert browser.process
            browser.process.terminate()
            browser.process.wait(timeout=10)
        finally:
            os.kill(hub, signal.SIGCONT)
        browser.stop()


def test_browser_that_starts_while_another_quits_waits_for_it(binary):
    hangs = 'document.addEventListener("freeze", () => { for (;;); });'
    with running_browser(binary, "/page", pages={"/page": {"more": hangs}, "/other": {}}) as (browser, server):
        server.report("/page", "loaded")
        quitting = browser.process
        assert quitting
        quitting.terminate()
        # The browser waits three seconds for the page that hangs.
        time.sleep(1)
        assert quitting.poll() is None
        browser.start("/other")
        assert quitting.wait(timeout=TIMEOUT) == 0
        while (report := server.reports.get(timeout=TIMEOUT))["path"] != "/other":
            pass
        assert report["why"] == "loaded", report
        assert browser.process and browser.process.poll() is None


def unload_and_stop_on_the_way_back(browser, server, unload):
    while True:
        file = unload()
        server.commands.put({"name": "show", "path": "/page#pushed"})
        renderer = browser.stop_renderer_that_reads(file)
        server.answers.get(timeout=TIMEOUT)
        if renderer:
            return renderer
        server.wait_for_report("/page", "shown")


def quit_with_stopped_renderer(browser, renderer):
    assert browser.process
    browser.process.terminate()
    assert browser.process.wait(timeout=TIMEOUT) == 0
    with contextlib.suppress(ProcessLookupError):
        os.kill(renderer, signal.SIGKILL)
    browser.check_that_no_process_crashed()
    browser.process = None


def test_next_run_has_nothing_of_a_page_that_lost_its_shared_worker_on_its_way_back(binary):
    pages = {
        "/page": {"more": uses_worker('new SharedWorker("/worker.js").port') + MANY_OBJECTS, "types_text": False},
        "/worker.js": worker_that_answers_after('self.channel = new BroadcastChannel("news");'),
        "/other": {**NEVER_SAVED, "more": f'new BroadcastChannel("news").postMessage(1); {HOLDS_WHAT_NO_FILE_HAS}'},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        server.report("/page", "loaded")
        browser.wait_for_session("/page#pushed", "1")

        def unload():
            unload_pages_and_wait_for_worker(browser, server, "/page")
            wait_until(lambda: browser.files("record"), "a later run has the page")
            (record,) = browser.files("record")
            return record.with_suffix(".page")

        renderer = unload_and_stop_on_the_way_back(browser, server, unload)
        server.run("open", "/other")
        wait_until(lambda: browser.files("worker") == [], "the shared worker is gone")
        quit_with_stopped_renderer(browser, renderer)
        assert browser.files("*") == []


# Only the settings page can clear the browsing data, and only DevTools can run a script in it.
SHOWS_SETTINGS = ("--devtools=0", "about:settings")


class SettingsPage(devtools.DevToolsClient):
    def __init__(self, browser):
        def port_in_log():
            ports = re.findall(r"DevTools server listening on port (\d+)", browser.log.read_text(errors="replace"))
            return int(ports[-1]) if ports else None

        wait_until(port_in_log, "DevTools can be used")
        super().__init__(port_in_log())
        self.watch_frame_targets()

    def tab(self):
        while True:
            self.send({"to": "root", "type": "listTabs"})
            answer = self.receive_matching(lambda packet: packet.get("from") == "root" and "tabs" in packet)
            for tab in answer["tabs"]:
                if tab["url"].startswith("about:settings"):
                    return tab
            time.sleep(0.05)

    def clear_site_data(self):
        what = {"cachedFiles": False, "history": False, "downloadHistory": False, "siteData": True}
        self.evaluate(f'ladybird.sendMessage("clearBrowsingData", {json.dumps(what)}); 1')


def test_cleared_site_data_takes_all_saved_pages_along(binary):
    pages = {"/page": COUNTS_WITH_SHARED_WORKER, "/worker.js": COUNTING_WORKER, "/hidden": {}, "/away": USER_TYPED}
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        lives = {"/page": server.report("/page", "counted")["life"]}
        unload_pages_and_wait_for_worker(browser, server, "/page")
        browser.wait_for_session("/page#pushed", "1")
        browser.stop()

        # Nobody comes to the tab of the first page in this run.
        browser.start(options=SHOWS_SETTINGS)
        for path in ("/hidden", "/away"):
            server.run("open", path)
            lives[path] = server.wait_for_report(path, "loaded")["life"]
        assert server.run("unload", "/away#pushed") is True
        wait_until(lambda: len(browser.files("record")) == 3, "a later run has all pages")
        assert len(browser.files("worker")) == 1

        with contextlib.closing(SettingsPage(browser)) as settings:
            settings.clear_site_data()
            wait_until(lambda: browser.files("*") == [], "all files are gone")
        for path, why, goes_on in (("/away", "loaded", False), ("/hidden", "shown", True)):
            server.run("show", f"{path}#pushed")
            assert (server.wait_for_report(path, why)["life"] == lives[path]) is goes_on, path
        close_tabs_beside_unopened_page(server, "/hidden#pushed", "/away#pushed", "about:settings", "about:blank")
        assert server.wait_for_report("/page", "counted")["life"] != lives["/page"]


def test_next_run_has_nothing_of_a_page_that_was_cleared_on_its_way_back(binary):
    with running_browser(binary, pages={"/page": {"more": MANY_OBJECTS, "types_text": False}}) as (browser, server):
        browser.start("/page", options=SHOWS_SETTINGS)
        server.wait_for_report("/page", "loaded")
        browser.wait_for_session("/page#pushed", "1")

        def unload():
            assert server.run("unload", "/page#pushed") is True
            return browser.files()[0]

        with contextlib.closing(SettingsPage(browser)) as settings:
            renderer = unload_and_stop_on_the_way_back(browser, server, unload)
            settings.clear_site_data()
            wait_until(lambda: browser.files("*") == [], "all files are gone")
        quit_with_stopped_renderer(browser, renderer)
        assert browser.files("*") == []


def test_page_stays_if_its_tab_closes_while_its_record_is_written(binary):
    # The record has the session storage of the page, so it takes a while to write.
    has_much = """
        const random_text = () => Array.from(crypto.getRandomValues(new Uint8Array(65536)), byte => String.fromCharCode(byte + 32)).join("");
        for (let i = 0; i < 32; ++i)
            sessionStorage.setItem(`much ${i}`, random_text());
    """
    pages = {"/page": {"more": has_much + USER_TYPED["more"]}, "/acts": ACTS_UNTIL_THE_END}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_for_next_run(browser, server)
        server.run("open", "/acts")
        server.wait_for_report("/acts", "loaded")
        # The user does not come back to the page in these runs.
        for _ in range(3):
            browser.stop()
            assert len(browser.files()) == len(browser.files("record")) == 1
            browser.start()
            server.wait_for_report("/acts", "loaded")
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "shown")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after


# A system that shuts down can end the renderers before the browser.
def test_page_whose_renderer_ended_first_goes_on_in_the_next_run(binary):
    takes_long_to_be_saved = """
        document.addEventListener("freeze", () => {
            const end = performance.now() + 2000;
            while (performance.now() < end);
        });
    """
    pages = {"/page": {}, "/other": {"more": takes_long_to_be_saved, "types_text": False}}
    saves_no_hidden_page = {"LADYBIRD_SECONDS_HIDDEN_BEFORE_PAGE_IS_SAVED_FOR_TESTING": "600"}
    with running_browser(binary, "/other", pages=pages, environment=saves_no_hidden_page) as (browser, server):
        server.report("/other", "loaded")
        server.run("open", "/page")
        before = server.wait_for_report("/page", "loaded")
        # The page stands still by then, until the other one is saved as well.
        ends_renderers = threading.Thread(target=lambda: (browser.wait_for_record(), end_renderers(browser)))
        ends_renderers.start()
        browser.stop()
        ends_renderers.join()
        assert len(browser.files()) == len(browser.files("record")) == 1
        browser.start()
        after = server.wait_for_report("/page", "resumed")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after


def end_renderers(browser):
    for process in browser.renderers():
        with contextlib.suppress(ProcessLookupError):
            os.kill(process, signal.SIGKILL)


# The hidden page is saved right away the first time.
# The browser gives a page two seconds to come to rest.
TAKES_LONG_TO_FREEZE_LATER = """
    document.addEventListener("resume", () => {
        document.addEventListener("freeze", () => {
            const end = performance.now() + 1500;
            while (performance.now() < end);
        }, { once: true });
    }, { once: true });
"""


def test_older_copy_goes_without_the_newer_one_that_is_being_saved(binary):
    has_much = "window.much = crypto.getRandomValues(new Uint8Array(65536)); window.more = Array.from({ length: LENGTH }, () => much.slice());"
    pages = {
        "/page": {"more": TAKES_LONG_TO_FREEZE_LATER + has_much.replace("LENGTH", "400"), "types_text": False},
        "/needs-room": {"more": has_much.replace("LENGTH", "200"), "types_text": False},
    }
    with running_browser(binary, pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        # There is room for the older copy, or for the newer one, but not for the page of the other tab beside it.
        browser.start("/page", environment={"LADYBIRD_SAVED_PAGES_SIZE_FOR_TESTING": str(35 << 20)})
        before = server.report("/page", "loaded")
        server.run("open", "/needs-room")
        server.wait_for_report("/needs-room", "loaded")
        wait_until(lambda: browser.files("record"), "the hidden page is saved")
        (copy,) = browser.files()
        server.run("start_to_unload", "/page#pushed")
        assert server.run("unload", "/needs-room#pushed") is True
        assert copy not in browser.files()
        wait_until(lambda: is_unloaded(server, "/page#pushed"), "the page is unloaded")
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "shown")["life"] == before["life"]


def test_page_is_saved_again_if_its_worker_hears_of_something_meanwhile(binary):
    # Only the worker in the older copy still listens.
    listens_until_told = 'const news = new BroadcastChannel("news"); self.onmessage = () => news.close();'
    stops_listening = 'document.addEventListener("resume", () => port.postMessage("stop"), { once: true });'
    pages = {
        "/page": {
            "more": TAKES_LONG_TO_FREEZE_LATER + uses_worker('new Worker("/worker.js")') + stops_listening,
            "types_text": False,
        },
        "/worker.js": worker_that_answers_after(listens_until_told),
        "/other": {"types_text": False},
        "/tells": {"more": 'new BroadcastChannel("news").postMessage(1);', "types_text": False},
    }
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("open", "/other")
        server.wait_for_report("/other", "loaded")
        wait_until(lambda: browser.files("record"), "the hidden page is saved")
        (copy,) = browser.files()
        server.run("start_to_unload", "/page#pushed")
        server.run("open", "/tells")
        server.wait_for_report("/tells", "loaded")
        wait_until(lambda: copy not in browser.files(), "the older copy is gone")
        wait_until(lambda: is_unloaded(server, "/page#pushed"), "the page is unloaded")
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "shown")["life"] == before["life"]


def test_page_whose_service_worker_ended_while_the_browser_quit_is_loaded_again(binary):
    pages = {
        "/page": {"more": ASKS_SERVICE_WORKER},
        "/worker.js": service_worker(1),
        "/held": {},
        "/hangs": {"more": 'document.addEventListener("freeze", () => { for (;;); });', "types_text": False},
    }
    with running_browser(binary, pages=pages) as (browser, server):
        answer_may_come = server.held_paths["/held"] = threading.Event()
        browser.start("/page")
        before = server.wait_for_report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        pin_unloaded_page(browser, server)
        server.run("open", "/hangs")
        server.wait_for_report("/hangs", "loaded")
        browser.wait_for_session("/hangs#pushed", "1")

        # The windows only close once the UI process goes on, long after the pages were left to the next run.
        ui = browser.process
        assert ui
        ui.terminate()
        time.sleep(1)
        ui.send_signal(signal.SIGSTOP)
        wait_until(
            lambda: "is not saved: the browser quits" in browser.log.read_text(errors="replace"), "all pages are left"
        )
        for renderer in browser.renderers():
            os.kill(renderer, signal.SIGKILL)
        time.sleep(1)
        ui.send_signal(signal.SIGCONT)
        assert ui.wait(timeout=TIMEOUT) == 0
        browser.check_that_no_process_crashed()
        browser.process = None

        assert browser.files("*") == []
        answer_may_come.set()
        browser.start()
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "loaded")["life"] != before["life"]


# The user can come back to a tab and send it elsewhere at once.
def test_page_whose_return_was_cut_off_still_has_its_shared_worker(binary):
    with pages_that_share_a_worker(binary) as (browser, server, before):
        times_cut_off = 0
        for _ in range(5):
            assert server.run("unload", "/page#pushed") is True
            server.run("show_and_go", "/page#pushed", to="/nothing")
            server.run("show", "/other#pushed")
            times_cut_off += server.run("describe", "/page#pushed")["discarded"]
            server.lives_that_reported()
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "shown")
            check_that_page_and_worker_went_on(before["/page"], after)
            before["/page"] = after
        assert times_cut_off > 0
        assert server.requests_for_pages() == []

        # A page that is to be loaded again leaves the worker to the other page.
        assert server.run("unload", "/page#pushed") is True
        server.run("show_and_reload", "/page#pushed")
        after = server.wait_for_report("/page", "counted")
        assert after["life"] != before["/page"]["life"]
        assert after["worker_life"] == before["/page"]["worker_life"]


# The tab can be sent elsewhere once a renderer has the file of its page, and before it shows the page.
def test_page_whose_return_ends_while_it_loads_is_in_its_file_again(binary):
    pages = {"/page": {"more": MANY_OBJECTS + USER_TYPED["more"]}, "/other": {"types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("open", "/other")
        server.wait_for_report("/other", "loaded")
        server.requests_for_pages()

        def unload():
            assert server.run("unload", "/page#pushed") is True
            (file,) = browser.files()
            return file

        times_cut_off = 0
        for _ in range(4):
            renderer = unload_and_stop_on_the_way_back(browser, server, unload)
            server.run("go", "/page#pushed", to="/nothing")
            os.kill(renderer, signal.SIGCONT)
            server.run("show", "/other#pushed")
            if is_unloaded(server, "/page#pushed"):
                times_cut_off += 1
                assert len(browser.files()) == len(browser.files("record")) == 1
                if times_cut_off == 1:
                    pin_unloaded_page(browser, server)
                    browser.kill_and_start_again()
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "shown")
            assert (after["life"], after["text"]) == (before["life"], before["text"]), after
            # A pinned tab is not unloaded.
            server.run("pin", "/page#pushed", pinned=False)
        assert times_cut_off > 0
        assert "/page" not in server.requests_for_pages()


# The record would have been written again at a moment in which a renderer has the page.
def test_page_that_did_not_come_back_hears_in_the_next_run_of_what_others_did(binary):
    hears = """
        const numbers = [];
        addEventListener("storage", ({ newValue }) => numbers.push(Number(newValue)));
        window.describe_worker = () => ({ numbers, stored_number: Number(localStorage.getItem("number")) });
        document.addEventListener("resume", () => setTimeout(() => tell("later"), 500));
    """
    count = 'localStorage.setItem("number", Number(localStorage.getItem("number")) + 1); await cookieStore.getAll();'
    pages = {
        "/page": {"more": MANY_OBJECTS + USER_TYPED["more"] + hears},
        "/counts": {"more": count, "types_text": False},
        "/other": {"types_text": False},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_for_next_run(browser, server)

        def count_once():
            server.run("open", "/counts")
            server.wait_for_report("/counts", "loaded")
            server.run("close", "/counts#pushed")

        def unload_and_count():
            assert server.run("unload", "/page#pushed") is True
            (file,) = browser.files()
            count_once()
            return file

        server.run("open", "/other")
        while True:
            renderer = unload_and_stop_on_the_way_back(browser, server, unload_and_count)
            time.sleep(2)
            server.run("go", "/page#pushed", to="/nothing")
            os.kill(renderer, signal.SIGCONT)
            server.run("show", "/other#pushed")
            if is_unloaded(server, "/page#pushed"):
                break
        count_once()
        time.sleep(4)
        browser.kill()
        browser.start()
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "later")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after
        assert after["numbers"][-1] == after["stored_number"], after


def test_tab_whose_page_hangs_goes_if_the_memory_runs_out(binary):
    hangs = 'document.addEventListener("visibilitychange", () => { while (document.hidden); });'
    pages = {"/page": {"more": hangs, "types_text": False}, "/other": {"types_text": False}}
    environment = {"LADYBIRD_SECONDS_HIDDEN_UNDER_MEMORY_PRESSURE_FOR_TESTING": "1"}
    with running_browser(binary, "/page", pages=pages, environment=environment) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("open", "/other")
        server.wait_for_report("/other", "loaded")
        wait_until(lambda: server.run("describe", "/page#pushed")["discarded"], "the tab is unloaded")
        assert browser.files() == [], "a page that hangs can't be saved"
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "loaded")["life"] != before["life"]


def test_page_of_a_private_window_leaves_no_file(binary):
    # The user sees the other page, so the browser would save this one, and then unload it for its memory.
    environment = {**SAVES_HIDDEN_PAGES_SOON, "LADYBIRD_SECONDS_HIDDEN_UNDER_MEMORY_PRESSURE_FOR_TESTING": "3"}
    pages = {"/page": {"types_text": False}, "/other": {"types_text": False}}
    with running_browser(binary, pages=pages, environment=environment) as (browser, server):
        browser.start("/page", "/other", options=("--new-window", "--private"))
        reports = [server.reports.get(timeout=TIMEOUT) for _ in pages]
        assert {report["path"] for report in reports} == set(pages), reports
        wait_until(lambda: "PrivateSession" in browser.log.read_text(errors="replace"), "a page is not saved")
        time.sleep(6)
        assert browser.files("*") == []
        browser.stop()
        assert browser.files("*") == []


def test_tab_loads_its_page_again_if_that_hung_after_it_changed_its_history(binary):
    environment = {"LADYBIRD_SECONDS_HIDDEN_UNDER_MEMORY_PRESSURE_FOR_TESTING": "1"}
    for changes_history in ('history.replaceState(null, "");', 'history.pushState(null, "");'):
        hangs = f"""
            document.addEventListener("visibilitychange", () => {{
                {changes_history}
                while (document.hidden);
            }});
        """
        pages = {"/page": {"more": hangs, "types_text": False}, "/other": {"types_text": False}}
        with running_browser(binary, "/page", pages=pages, environment=environment) as (browser, server):
            before = server.report("/page", "loaded")
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            wait_until(lambda: is_unloaded(server, "/page#pushed"), "the tab is unloaded")
            server.run("show", "/page#pushed")
            assert server.wait_for_report("/page", "loaded")["life"] != before["life"], changes_history


# The tab waits for a server then, and not for a page that hangs.
def test_page_with_a_slow_frame_is_not_closed_as_if_it_hung(binary):
    goes_back_in_frame = """
        const frame = document.createElement("iframe");
        for (const path of ["/frame", "/another-frame"]) {
            const is_loaded = new Promise(resolve => { frame.onload = resolve; });
            if (frame.isConnected)
                frame.contentWindow.location = path;
            else {
                frame.src = path;
                document.body.append(frame);
            }
            await is_loaded;
            await new Promise(resolve => setTimeout(resolve));
        }
        document.addEventListener("visibilitychange", () => {
            if (document.hidden)
                history.back();
        });
    """
    frame = {"contents": "<!DOCTYPE html>a frame", "headers": [("Cache-Control", "no-store")]}
    pages = {
        "/page": {"more": goes_back_in_frame, "types_text": False},
        "/frame": frame,
        "/another-frame": frame,
        "/other": {"types_text": False},
    }
    environment = {"LADYBIRD_SECONDS_HIDDEN_UNDER_MEMORY_PRESSURE_FOR_TESTING": "1"}
    with running_browser(binary, "/page", pages=pages, environment=environment) as (browser, server):
        before = server.report("/page", "loaded")
        server.requests_for_pages()
        answer_may_come = server.held_paths["/frame"] = threading.Event()
        server.run("open", "/other")
        server.wait_for_report("/other", "loaded")
        wait_until(lambda: "Discarding tab" in browser.log.read_text(errors="replace"), "the tab is to be unloaded")
        assert "/frame" in server.requests_for_pages()
        # A page that hangs is closed after a second.
        time.sleep(3)
        server.run("show", "/page#pushed")
        assert server.wait_for_report("/page", "shown")["life"] == before["life"]
        answer_may_come.set()


def test_extension_that_clears_data_takes_all_pages_but_those_with_typed_text(binary):
    # The page reports on its first frame, which a frame of another origin does not allow.
    has_two_frames = 'document.body.append(document.createElement("iframe"));' + HAS_FRAME_OF_ANOTHER_ORIGIN
    pages = {
        "/page": USER_TYPED,
        "/untouched": {},
        "/around": {"more": has_two_frames.replace("return;", "")},
        "/frame": {"contents": "<!DOCTYPE html>a frame"},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_for_next_run(browser, server)
        files_of_page = browser.files("*")

        def clear(*hosts, **types):
            options = {"hostnames": hosts} if hosts else {}
            server.run("clear", "", options=options, types=types or {"cookies": True})

        around = f"http://app.site.localhost:{server.server_port}/around"
        for address, why, clears in (
            ("/untouched", "its site", lambda: clear("127.0.0.1")),
            (
                "/untouched",
                "its site, with the port",
                lambda: clear(f"127.0.0.1:{server.server_port}", localStorage=True),
            ),
            ("/untouched", "all sites", clear),
            ("/untouched", "the cache", lambda: clear(cache=True)),
            (around, "the site of its frame", lambda: clear("other.site.localhost")),
        ):
            path = "/around" if address == around else address
            server.run("open", address)
            life = server.wait_for_report(path, "loaded")["life"]
            assert server.run("unload", f"{address}#pushed") is True, why
            clear("example.com")
            assert len(browser.files()) == 2, why
            clears()
            wait_until(lambda: browser.files("*") == files_of_page, f"only the page with typed text stays: {why}")
            server.run("show", f"{address}#pushed")
            assert server.wait_for_report(path, "loaded")["life"] != life, why
            server.run("close", f"{address}#pushed")

        # Nobody has come to the tab in this run yet.
        browser.stop()
        browser.start()
        clear()
        clear(cache=True)
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "shown")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after


def test_copy_of_a_hidden_page_goes_for_what_it_had_the_browser_do(binary):
    registers = 'await navigator.serviceWorker.register("/worker.js"); await navigator.serviceWorker.ready;'
    for prepares, acts in (
        ("", 'navigator.serviceWorker.register("/worker.js");'),
        # A page that has the object for it could not be saved.
        (registers, "navigator.serviceWorker.ready.then(({ navigationPreload }) => navigationPreload.enable());"),
        ("", 'new Notification("news");'),
        # The server has nothing there, so nothing is stored.
        ("", 'Object.assign(document.createElement("a"), { href: "/nothing", download: "" }).click();'),
    ):
        pages = {
            "/page": {
                "more": f'{prepares} document.addEventListener("resume", () => {{ {acts} tell("acted"); }});',
                "types_text": False,
            },
            "/worker.js": {"contents": "// does nothing", "content_type": "text/javascript"},
            "/other": {"types_text": False},
        }
        with running_browser(binary, pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            may_notify = {"origin": server.address_of("/")[:-1], "permission": "notifications", "decision": "allow"}
            permissions = {"version": 1, "decisions": [may_notify], "embargoes": []}
            (browser.profile / "config" / "Permissions.json").write_text(json.dumps(permissions))
            browser.start("/page")
            server.report("/page", "loaded")
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            server.wait_for_report("/page", "acted")
            wait_until_copy_is_gone_since_page_went_on(browser, acts)


def kill_once_it_has_the_page(renderer):
    os.kill(renderer, signal.SIGCONT)
    # The tab has the document by then, and the many objects of the page are not there yet.
    time.sleep(0.1)
    os.kill(renderer, signal.SIGKILL)


def test_page_with_typed_text_gets_a_second_renderer_but_no_third_one(binary):
    pages = {"/page": {"more": MANY_OBJECTS + USER_TYPED["more"]}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        files = []

        def unload():
            assert server.run("unload", "/page#pushed") is True
            files[:] = browser.files()
            return files[0]

        kill_once_it_has_the_page(unload_and_stop_on_the_way_back(browser, server, unload))
        after = server.wait_for_report("/page", "shown")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after

        while True:
            kill_once_it_has_the_page(unload_and_stop_on_the_way_back(browser, server, unload))
            if renderer := browser.stop_renderer_that_reads(files[0]):
                break
            server.wait_for_report("/page", "shown")
        kill_once_it_has_the_page(renderer)
        assert server.wait_for_report("/page", "loaded")["life"] != before["life"]
        assert browser.files() == []


def test_page_with_typed_text_that_could_not_wake_waits_for_the_user(binary):
    pages = {"/page": {"more": MANY_OBJECTS + HEARS_NUMBERS + USER_TYPED["more"]}, "/teller": tells_much(0)}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "loaded")
        while True:
            assert server.run("unload", "/page#pushed") is True
            (page,) = browser.files()
            server.run("open", "/teller")
            if renderer := browser.stop_renderer_that_reads(page):
                break
            server.run("show", "/page#pushed")
            server.wait_for_report("/page", "shown")
            server.run("close", "/teller#pushed")
        kill_once_it_has_the_page(renderer)
        wait_until(lambda: "CouldNotBeWoken" in browser.log.read_text(errors="replace"), "the renderer is gone")
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "shown")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after


# It is by far the biggest one.
def kill_renderer_of_page(browser):
    def size(process):
        return int(Path(f"/proc/{process}/statm").read_text().split()[1])

    os.kill(max(browser.renderers(), key=size), signal.SIGKILL)


def test_page_with_typed_text_keeps_its_file_while_it_is_awake_in_the_background(binary):
    pages = {"/page": {"more": MANY_OBJECTS + HEARS_NUMBERS + USER_TYPED["more"]}, "/teller": tells_much(0)}

    def kill_browser(browser):
        browser.kill()
        browser.start()

    for kill in (kill_renderer_of_page, kill_browser):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = unload_for_next_run(browser, server)
            server.run("open", "/teller")
            check_that_hidden_page_heard_all(server, before, 0)
            kill(browser)
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "shown")
            assert (after["life"], after["text"]) == (before["life"], before["text"]), (kill.__name__, after)


def test_page_with_typed_text_does_not_get_back_what_an_extension_cleared(binary):
    for another_run in (False, True):
        with running_browser(binary, "/page", pages={"/page": USER_TYPED}) as (browser, server):
            before = unload_for_next_run(browser, server)
            assert before["session"] == "value", before
            server.run("clear", "", options={"hostnames": ["127.0.0.1"]}, types={"localStorage": True})
            if another_run:
                # The browser writes the record again a moment later.
                time.sleep(4)
                browser.kill()
                browser.start()
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "shown")
            assert (after["life"], after["text"]) == (before["life"], before["text"]), after
            assert after["session"] is None, (another_run, after)


def test_copy_of_a_hidden_page_goes_when_the_page_sends_a_form(binary):
    for target in ("", "frame"):
        # The server reads the body as JSON.
        sends_form = f"""
            document.body.insertAdjacentHTML("beforeend", `
                <iframe name="frame"></iframe>
                <form action="/orders" method="post" enctype="text/plain" target="{target}">
                    <input type="hidden" name='"' value='"'>
                </form>
            `);
            document.addEventListener("resume", () => document.forms[0].submit(), {{ once: true }});
        """
        pages = {"/page": {"more": sends_form, "types_text": False}, "/other": {"types_text": False}}
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            server.report("/page", "loaded")
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            wait_until(lambda: server.orders, "the form is sent")
            wait_until_copy_is_gone_since_page_went_on(browser, f"a form was sent to {target or 'its own tab'}")


DESCRIBES_ITS_ADDRESS = """
    window.describe_worker = () => ({ address: location.pathname + location.search + location.hash });
    addEventListener("popstate", () => tell("popstate"));
"""


def address_in_session(browser):
    with contextlib.closing(sqlite3.connect(browser.session_database)) as database:
        ((address,),) = database.execute("SELECT active_url FROM SessionTabs WHERE pinned")
        return address


# A page that is back from its file does not know of the answers that it got after it was saved, and asks again.
ASKS_WHAT_TO_DO_ONCE_IT_RESUMES = """
    document.addEventListener("resume", async () => {
        for (let number = 1, what; what = await (await fetch(`/what-to-do?${number}`)).text(); ++number)
            eval(what);
    });
"""


@contextlib.contextmanager
def hidden_page_gets_to_do(server, *scripts):
    paths = [f"/what-to-do?{number}" for number, script in enumerate(scripts, 1)]
    for path, script in zip(paths, scripts, strict=True):
        server.add_page(path, contents=script)
    server.held_paths[paths[0]] = threading.Event()
    yield server.held_paths[paths[0]].set
    for path in paths:
        del server.pages[path]


def check_page_that_changed_its_url(binary, change, times):
    changes_its_url = f"""
        {USER_TYPED["more"]}
        {DESCRIBES_ITS_ADDRESS}
        {ASKS_WHAT_TO_DO_ONCE_IT_RESUMES}
        new BroadcastChannel("news").onmessage = () => history.forward();
    """
    pages = {
        **dict.fromkeys(("/page", "/page?1", "/page?2"), {"more": changes_its_url}),
        "/other": {"types_text": False},
        "/tells-to-go-forward": {"more": 'new BroadcastChannel("news").postMessage("");', "types_text": False},
    }
    # No newer copy takes the place of the one from before the first change.
    changes = [
        f'{{ const to = "{to}"; {change}; {HOLDS_WHAT_NO_FILE_HAS} tell("changed"); }}'
        for to in ("/page?1#a", "/page?2#b")[:times]
    ]
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("pin", "/page#pushed")
        with hidden_page_gets_to_do(server, *changes) as let_it_change:
            server.run("open", "/other")
            server.wait_for_report("/other", "loaded")
            browser.wait_for_record()
            let_it_change()
            reports = [server.wait_for_report("/page", "changed") for _ in changes]
            changed, last_change = reports[0], reports[-1]
            assert changed["address"] != before["address"], changed
        browser.wait_for_session(last_change["address"], "pinned")
        browser.kill()
        server.requests_for_pages()
        # The second time it is the tab that the user had in front.
        for address, why in ((last_change["address"], "shown"), (before["address"], "resumed")):
            # The browser writes the session as it quits.
            if browser.process:
                browser.stop()
            assert address_in_session(browser) == server.address_of(address)
            browser.start()
            # It can be back before it is shown, and has the URL that it was saved at then.
            server.run("show", "the pinned tab")
            after = server.wait_for_report("/page", why)
            for name in ("life", "text", "address", "state"):
                assert after[name] == before[name], (name, before, after)
        if "replaceState" not in change:
            server.run("open", "/tells-to-go-forward")
            forward = server.wait_for_report("/page", "popstate")
            for name in ("life", "address", "state"):
                assert forward[name] == {**changed, "life": before["life"]}[name], (name, changed, forward)
        assert not any(path.startswith("/page") for path in server.requests_for_pages())
        if "replaceState" in change:
            server.run("reload", before["address"])
            server.wait_for_report("/page", "loaded")
            assert server.requests_for_pages() == ["/page"]


WAYS_TO_CHANGE_THE_URL = (
    'history.replaceState({ to }, "", to)',
    'history.pushState({ to }, "", to)',
    'location.hash = new URL(to, "http://localhost").hash',
)


def test_tab_goes_back_to_the_url_that_its_page_with_typed_text_was_saved_at(binary):
    for change in WAYS_TO_CHANGE_THE_URL:
        check_page_that_changed_its_url(binary, change, times=1)


def test_tab_goes_back_to_the_url_of_a_page_that_changed_it_twice(binary):
    for change in WAYS_TO_CHANGE_THE_URL:
        check_page_that_changed_its_url(binary, change, times=2)


def test_page_with_typed_text_comes_back_with_an_older_session(binary):
    goes_back = 'new BroadcastChannel("news").onmessage = () => history.back();'
    pages = {
        "/page": {"more": USER_TYPED["more"] + DESCRIBES_ITS_ADDRESS + goes_back},
        "/other": {"types_text": False},
        "/tells-to-go-back": {"more": 'new BroadcastChannel("news").postMessage("back");', "types_text": False},
    }
    with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
        before = server.report("/page", "loaded")
        server.run("pin", "/page#pushed")
        browser.wait_for_session("/page#pushed", "pinned")
        older_session = browser.session_database.with_suffix(".older")
        with (
            contextlib.closing(sqlite3.connect(browser.session_database)) as database,
            contextlib.closing(sqlite3.connect(older_session)) as copy,
        ):
            database.backup(copy)
        server.run("go", "/page#pushed", to="/page#later")
        server.run("open", "/other")
        server.wait_for_report("/other", "loaded")
        browser.wait_for_record()
        browser.kill()
        for end in ("-wal", "-shm"):
            Path(f"{browser.session_database}{end}").unlink(missing_ok=True)
        older_session.rename(browser.session_database)
        assert address_in_session(browser) == server.address_of("/page#pushed")
        server.requests_for_pages()
        browser.start()
        after = server.wait_for_report("/page", "shown")
        assert (after["life"], after["text"], after["address"]) == (before["life"], before["text"], "/page#later"), (
            after
        )
        browser.wait_for_session("/page#later", "pinned")
        server.run("open", "/tells-to-go-back")
        back = server.wait_for_report("/page", "popstate")
        for name in ("life", "address", "state"):
            assert back[name] == before[name], (name, before, back)
        assert "/page" not in server.requests_for_pages()


def test_tab_goes_back_to_the_url_of_a_page_whose_renderer_ended_while_it_was_awake_in_the_background(binary):
    asks = DESCRIBES_ITS_ADDRESS + ASKS_WHAT_TO_DO_ONCE_IT_RESUMES
    page = {"more": MANY_OBJECTS + HEARS_NUMBERS + USER_TYPED["more"] + asks}
    with running_browser(binary, "/page", pages={"/page": page, "/teller": tells_much(0)}) as (browser, server):
        before = unload_for_next_run(browser, server)
        with hidden_page_gets_to_do(server, 'history.pushState({ number: 8 }, "", "#later");') as let_it_change:
            let_it_change()
            server.run("open", "/teller")
            check_that_hidden_page_heard_all(server, before, 0)
            server.run("describe", "/page#later")
        kill_renderer_of_page(browser)
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "shown")
        for name in ("life", "text", "address", "state"):
            assert after[name] == before[name], (name, before, after)


def test_tab_does_not_go_back_to_a_page_with_typed_text_that_went_on_to_another_one(binary):
    for goes_on in (
        'history.pushState({}, "", "/page?1#a"); location.href = "/elsewhere";',
        # The other page gets the navigation API key of the one with the text.
        'history.replaceState({}, "", "/page?1#a"); location.replace("/elsewhere");',
    ):
        pages = {
            "/page": {"more": USER_TYPED["more"] + ASKS_WHAT_TO_DO_ONCE_IT_RESUMES},
            "/elsewhere": {"types_text": False},
            "/other": {"types_text": False},
        }
        with running_browser(binary, "/page", pages=pages, environment=SAVES_HIDDEN_PAGES_SOON) as (browser, server):
            server.report("/page", "loaded")
            server.run("pin", "/page#pushed")
            with hidden_page_gets_to_do(server, goes_on) as let_it_go_on:
                server.run("open", "/other")
                server.wait_for_report("/other", "loaded")
                browser.wait_for_record()
                let_it_go_on()
                server.wait_for_report("/elsewhere", "loaded")
            browser.wait_for_session("/elsewhere#pushed", "pinned")
            browser.kill()
            server.requests_for_pages()
            browser.start()
            server.run("show", "the pinned tab")
            assert server.wait_for_report_that_starts_with("/elsewhere", "")["text"] == "", goes_on
            assert not any(path.startswith("/page") for path in server.requests_for_pages()), goes_on


def test_next_run_tells_a_page_all_but_what_its_service_worker_handed_over(binary):
    hands_over = """
        onmessage = event => event.waitUntil((async () => {
            const page = (await clients.matchAll()).find(({ url }) => new URL(url).pathname === "/page");
            page.postMessage("a port", [new MessageChannel().port2]);
            await send({ why: "handed over" });
        })());
    """
    more = f"""
        {USES_SERVICE_WORKER}
        {USER_TYPED["more"]}
        addEventListener("storage", ({{ newValue }}) => tell(newValue));
    """
    stores = 'localStorage.setItem("key", "stored"); await cookieStore.getAll();'
    for end in (Browser.stop, Browser.kill):
        with browser_with_service_worker(binary, more, hands_over) as (browser, server, before, answer_may_come):
            answer_may_come.set()
            server.add_page("/asks", **ASKS_THE_SERVICE_WORKER_OF_ANOTHER_PAGE)
            server.add_page("/stores", more=stores, types_text=False)
            assert server.run("unload", "/page#pushed") is True
            pin_unloaded_page(browser, server)
            server.run("open", "/asks")
            server.wait_for_report("/worker.js", "handed over")
            server.run("open", "/stores")
            server.wait_for_report("/stores", "loaded")
            # The browser writes the record again a moment later.
            time.sleep(4)
            end(browser)
            browser.start()
            server.run("show", "/page#pushed")
            after = server.wait_for_report("/page", "stored")
            assert (after["life"], after["text"]) == (before["life"], before["text"]), (end, after)


def test_record_that_could_not_be_written_is_written_later(binary):
    hears = 'addEventListener("storage", ({ newValue }) => tell(newValue));'
    stores = 'localStorage.setItem("key", "stored"); await cookieStore.getAll();'
    pages = {"/page": {"more": USER_TYPED["more"] + hears}, "/stores": {"more": stores, "types_text": False}}
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = unload_for_next_run(browser, server)
        (record,) = browser.files("record")
        record_before = record.read_bytes()
        is_in_the_way = record.with_suffix(".partial")
        is_in_the_way.mkdir()
        server.run("open", "/stores")
        server.wait_for_report("/stores", "loaded")
        failed = "Unable to keep a saved page beyond this run"
        wait_until(lambda: failed in browser.log.read_text(errors="replace"), "the record can't be written")
        is_in_the_way.rmdir()
        wait_until(lambda: record.read_bytes() != record_before, "the record is written", timeout=20)
        browser.kill()
        browser.start()
        server.run("show", "/page#pushed")
        after = server.wait_for_report("/page", "stored")
        assert (after["life"], after["text"]) == (before["life"], before["text"]), after


# The page may be why the browser ended, but what the user typed is worth one more try.
def test_page_with_typed_text_is_tried_once_more_after_a_kill(binary):
    pages = {"/page": {"more": MANY_OBJECTS + USER_TYPED["more"]}}
    for times_to_cut_off in (1, 2):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = unload_for_next_run(browser, server)
            times_cut_off = 0
            while times_cut_off < times_to_cut_off:
                (page,) = browser.files()
                # The browser wakes a pinned tab by itself.
                browser.kill_and_start_again()
                if browser.stop_renderer_that_reads(page) is not None:
                    times_cut_off += 1
                    continue
                times_cut_off = 0
                server.run("show", "/page#pushed")
                server.wait_for_report("/page", "shown")
                server.run("pin", "/page#pushed", pinned=False)
                assert server.run("unload", "/page#pushed") is True
                server.run("pin", "/page#pushed")
                browser.wait_for_session("/page#pushed", "pinned")
            browser.kill_and_start_again()
            if times_to_cut_off == 1:
                server.run("show", "/page#pushed")
                after = server.wait_for_report("/page", "shown")
                assert (after["life"], after["text"]) == (before["life"], before["text"]), after
            else:
                assert server.wait_for_report("/page", "loaded")["life"] != before["life"]


def main():
    assert ctypes.CDLL(None).prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0
    tests = {name: test for name, test in globals().items() if name.startswith("test_")}
    names = sys.argv[2:] or list(tests)
    unknown_names = [name for name in names if name not in tests]
    assert not unknown_names, f"There are no tests with these names: {unknown_names}"
    for name in names:
        print(f"{name}...", flush=True)
        tests[name](sys.argv[1])


if __name__ == "__main__":
    main()
