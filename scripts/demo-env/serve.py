#!/usr/bin/env python3
"""Serve the demo world: a real darkmux daemon, with two route families
overridden from fixtures.

    ./serve.py                 # -> http://localhost:8799

Everything the daemon can derive from records it DOES derive — this proxy
forwards `/`, `/flow/*`, `/runs`, `/missions`, `/fleet/*`, the mission graph
and most `/panel/*` untouched, so the screenshots show the real UI reading a
real backend. Only what a probe would answer from THIS machine is replaced:

    /machine/specs|resources|status   the 256 GB M5 Ultra
    /panel/doctor, /panel/machine-status

`generated_at_ms` is restamped on the way out. The machine lens renders a
gather's age, and a fixture frozen at build time would render as increasingly
stale — the one field whose build-time value is wrong by construction.
"""
import argparse, http.server, json, os, pathlib, re, signal, socket, subprocess, sys, time, urllib.error, urllib.request

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent


def path_spellings(p):
    """`p` as darkmux may print it: absolute, and `~`-relative when it sits
    under the home directory (doctor's hints print `~` since #3081, so a
    scrub keyed on the absolute path alone let the demo home leak)."""
    out = [str(p)]
    try:
        out.append(f"~/{pathlib.Path(p).relative_to(pathlib.Path.home())}")
    except ValueError:
        pass
    return out
sys.path.insert(0, str(HERE))
from lib_identity_scrub import scrub as _identity_scrub, FORBIDDEN  # noqa: E402
from lib_demo_env import add_binary_flag, demo_binary, without_retired_env  # noqa: E402

MACHINE_ROUTES = {"/machine/specs": "specs", "/machine/resources": "resources",
                  "/machine/status": "status"}

# Presence rides the fleet substrate (Redis), which the demo deliberately does
# not run — so the daemon answers these `state: "off"` and the fleet lens shows
# no live machines. Same override rationale as /machine/*: fixture only what a
# probe (or a substrate) would have to answer.
FLEET_ROUTES = {"/fleet/machines/live": "fleet-machines-live.json",
                "/fleet/dispatches/live": "fleet-dispatches-live.json",
                "/fleet/view": "fleet-view.json"}


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_handler(inner, fx, hero, demo_uids, home):
    class H(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):        # quiet; the daemon logs its own
            pass

        def _send(self, code, body, ctype="application/json"):
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Access-Control-Allow-Origin", "*")
            self.end_headers()
            self.wfile.write(body)

        def _fixture(self, path):
            """A fixture for this route, restamped, or None to proxy."""
            base = self.path.split("?")[0]
            if base in MACHINE_ROUTES:
                f = fx / "machine" / f"{hero}.{MACHINE_ROUTES[base]}.json"
                if f.exists():
                    d = json.loads(f.read_text())
                    d["generated_at_ms"] = int(time.time() * 1000)
                    return json.dumps(d).encode()
            if base in FLEET_ROUTES:
                f = fx / FLEET_ROUTES[base]
                if f.exists():
                    d = json.loads(f.read_text())
                    now = int(time.time() * 1000)
                    # A heartbeat is only meaningful relative to now; a fixture
                    # frozen at build time reads as a fleet that went silent.
                    if base == "/fleet/view":
                        d["fetched_at_ms"] = now
                    else:
                        for m in d.get("machines", []):
                            m["beat_ts_ms"] = now
                    return json.dumps(d).encode()
            if base.startswith("/panel/"):
                pid = base[len("/panel/"):]
                # A width-captured panel (doctor) picks the nearest capture at
                # or below what the client asked for, mirroring what a real
                # daemon does by re-rendering. Without this a phone asking for
                # 42 columns got a 99-column render and the demo showed the
                # product overflowing when it does not.
                widths_f = fx / "panel" / "doctor-widths.json"
                if pid == "doctor" and widths_f.exists():
                    q = self.path.split("?", 1)[1] if "?" in self.path else ""
                    want = 100
                    for part in q.split("&"):
                        if part.startswith("cols="):
                            try:
                                want = int(part[5:])
                            except ValueError:
                                pass
                    widths = sorted(json.loads(widths_f.read_text()))
                    pick = max([w for w in widths if w <= want], default=widths[0])
                    f = fx / "panel" / f"doctor.{pick}.json"
                    if f.exists():
                        d = json.loads(f.read_text())
                        d["captured_ts_ms"] = int(time.time() * 1000)
                        d["age_ms"] = 0
                        return json.dumps(d).encode()
                f = fx / "panel" / f"{pid}.json"
                if f.exists():
                    d = json.loads(f.read_text())
                    d["captured_ts_ms"] = int(time.time() * 1000)
                    d["age_ms"] = 0
                    return json.dumps(d).encode()
            return None

        def _scrub_passthrough(self, data):
            """Rewrite identity carriers in a PASSTHROUGH response.

            The canned panels go through the importer's scrub at build time,
            but a passthrough panel is rendered LIVE by the daemon on THIS
            machine and never saw it. Three real leaks were caught this way,
            not by inspection: `lab fixture list` printed the demo home's
            real absolute path (`/Users/<you>/de-projects/.../screenshots/
            demo-home`) into a frame headed for a public docs page; once a
            real mission existed for `mission-status` to link to (#2032
            Packet 1), it rendered a deep-link URL through
            `darkmux_doctor::viewer_link_base` — this MACHINE's real
            Tailscale MagicDNS hostname (`http://macbook-pro.taild<...>.
            ts.net/mission/.../graph`), not the demo's fictional one; and
            (#2032 packet 3) `GET /lab/runs`, captured for the first time by
            `export_static.py`, answered `dir` with the demo home's real
            absolute filesystem path — a live daemon computation, never a
            flow-record field, so nothing upstream had ever scrubbed it. All
            three are the same failure shape (a probe- or daemon-computed
            value, not fixture content), so they get the same fix: scrub
            EVERY passthrough response (every route this handler proxies
            except `/flow/*`, which is scrubbed at import time and only
            needs the presence filter below), not just the one route that
            happened to be caught first.

            Reuses `lib_identity_scrub.scrub()` — the SAME rewrite
            `import_session.py`/`import_mission.py` run at build time —
            rather than a second hand-rolled pattern set that could drift
            from it. `FORBIDDEN` is the live backstop: if a scrubbed panel
            STILL carries a known identity pattern, the panel is replaced
            with a placeholder rather than shipped dirty, mirroring
            `build.py::canned_doctor`'s "omit rather than ship" rule for the
            live path.
            """
            try:
                text = data.decode()
            except UnicodeDecodeError:
                return data
            spellings = path_spellings(home) + path_spellings(ROOT)
            if not any(sp in text for sp in spellings) and "/Users/" not in text \
                    and not any(p.search(text) for p, _ in FORBIDDEN):
                return data
            for spelled in path_spellings(home):
                text = text.replace(spelled, "/home/demo/.darkmux")
            # Same repo-checkout-path leak `build.py::canned_doctor` guards
            # against, live here: `lab fixture list` names the built-in
            # fixture's real path under `ROOT` (`templates/builtin/lab-
            # fixtures/...`), which the generic scrub below does not fully
            # clean — it strips the `/Users/<name>` segment but leaves
            # whatever comes after, including a worktree's session-scoped
            # directory name. `home` is replaced first because it nests
            # under `ROOT`; replacing `ROOT` first would corrupt that match.
            for spelled in path_spellings(ROOT):
                text = text.replace(spelled, "/home/demo/darkmux")
            text = _identity_scrub(text)
            for pat, what in FORBIDDEN:
                m = pat.search(text)
                if m:
                    print(f"  ! passthrough panel still carries {what} "
                          f"({m.group(0)!r}) after scrub; panel body replaced "
                          f"rather than shipped dirty", file=sys.stderr)
                    # Every `/panel/*` response is `panel_payload`-shaped
                    # (`panel`, `argv`, `ansi_text`, …) — the console pane
                    # reads those fields directly, so withholding the panel
                    # means blanking `ansi_text`/`stderr_tail` IN that shape,
                    # not swapping in an unrelated object the pane cannot
                    # render at all.
                    # Only a PANEL payload has a body to blank. Every other
                    # route (/runs, /missions, /mission/:id/graph.json, ...)
                    # is a data shape the exporter writes to docs/demo
                    # verbatim, so the only safe answer is to refuse: the
                    # exception becomes a 502 in do_GET, export_static's
                    # urlopen raises on it, and the export stops instead of
                    # publishing the leak (review of #2032: the blanking
                    # branch used to ANNOTATE such a dict and forward it,
                    # leak included, while logging that it withheld it).
                    try:
                        payload = json.loads(text)
                    except (json.JSONDecodeError, TypeError):
                        payload = None
                    if isinstance(payload, dict) and "ansi_text" in payload:
                        payload["ansi_text"] = (
                            "panel content withheld: identity scrub could not "
                            "clear it for the demo world"
                        )
                        payload["stderr_tail"] = ""
                        return json.dumps(payload).encode()
                    raise RuntimeError(
                        f"withheld: passthrough response still carries {what} "
                        f"after the identity scrub; refusing to serve it"
                    )
            return text.encode()

        def _filter_flow(self, data):
            """Drop records for machines that are not in the demo world.

            The daemon self-emits one `machine.online` at startup
            (`presence_reconciler::emit_machine_online_edge`, called
            unconditionally — there is no knob) carrying THIS host's real
            hardware uid. In the demo flows dir that becomes a fourth machine
            card, duplicating the hero under a second uid. Filtering the READ
            is deliberate over pruning the file: no race with a daemon that is
            still writing, and `/runs` is unaffected either way because a
            presence record carries no session_id and so mints no run.
            """
            try:
                body = json.loads(data)
            except Exception:                                 # noqa: BLE001
                return data
            # `/flow/<date>` answers the `FlowRecordsResponse` envelope
            # (D5, #3035); the filter rewrites its `records` and `count`.
            if not isinstance(body, dict) or not isinstance(body.get("records"), list):
                return data
            recs = body["records"]
            # (#2850) Not only presence: the daemon's host sampler also writes
            # `machine.telemetry` and `machine.battery_health` for THIS host
            # (its real hardware uid, its real battery) into the demo flows
            # dir while serve.py runs. In the demo world, any record that
            # carries a machine_uid must belong to a demo machine.
            kept = [r for r in recs
                    if not r.get("machine_uid")
                    or r.get("machine_uid") in demo_uids]
            body["records"] = kept
            body["count"] = len(kept)
            return json.dumps(body).encode()

        def do_GET(self):
            # The viewer comes from the WORKING TREE, not the installed
            # binary. The inner daemon serves its own `include_str!`ed copy,
            # so proxying `/` meant a one-line CSS change could only be seen
            # after a full `cargo install` — and, worse, that a shot taken
            # here documented whatever binary happened to be on PATH rather
            # than the code under review. Reading the built asset makes
            # `bun run build` + reload the whole loop.
            if self.path.split("?")[0] in ("/", "/index.html"):
                asset = ROOT / "crates" / "darkmux-serve" / "assets" / "next.html"
                if asset.exists():
                    return self._send(200, asset.read_bytes(), "text/html; charset=utf-8")
            body = self._fixture(self.path)
            if body is not None:
                return self._send(200, body)
            if re.fullmatch(r"/flow/\d{4}-\d{2}-\d{2}/stream", self.path.split("?")[0]):
                return self._idle_stream()
            req = urllib.request.Request(inner + self.path)
            # The panel CSRF header must survive the hop or the daemon 403s
            # every passthrough panel (`panel requests require the
            # x-darkmux-panel header`). Forward the request headers the
            # daemon actually keys on rather than inventing a fresh set.
            for k in ("x-darkmux-panel", "accept", "authorization"):
                if self.headers.get(k):
                    req.add_header(k, self.headers[k])
            try:
                code, data, ctype = self._ask_daemon(req)
                if code < 400 and self.path.startswith("/flow/"):
                    data = self._filter_flow(data)
                else:
                    # Every OTHER passthrough route gets the same scrub —
                    # see `_scrub_passthrough`'s own doc for why this
                    # cannot be scoped to `/panel/*` alone any more.
                    data = self._scrub_passthrough(data)
                return self._send(code, data, ctype)
            except Exception as e:                        # noqa: BLE001
                return self._send(502, str(e).encode(), "text/plain")

        def _ask_daemon(self, req):
            """(status, body, content type); an error is an answer too. Why: #3807."""
            try:
                with urllib.request.urlopen(req, timeout=120) as r:
                    return r.status, r.read(), r.headers.get("Content-Type", "application/json")
            except urllib.error.HTTPError as e:
                return e.code, e.read(), e.headers.get("Content-Type", "text/plain")

        def _idle_stream(self):
            """The live tail, as an open stream that carries nothing.

            The proxy below reads a response to its end, which an SSE stream
            never reaches, so the page's stream never opened and every shot
            showed a page reconnecting to a daemon that was fine. The demo
            world is a still frame: its records are all in `/flow/<date>`,
            and an open, quiet stream is what a live page on an idle fleet
            holds. Comments only (no events), until the browser hangs up.
            """
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            try:
                self.wfile.write(b": demo world\n\n")
                self.wfile.flush()
                while True:
                    time.sleep(15)
                    self.wfile.write(b": keepalive\n\n")
                    self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                return

        def do_OPTIONS(self):
            self.send_response(204)
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Access-Control-Allow-Headers", "x-darkmux-panel, authorization")
            self.send_header("Access-Control-Allow-Methods", "GET, OPTIONS")
            self.send_header("Content-Length", "0")
            self.end_headers()
    return H


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=8799)
    ap.add_argument("--dir", default=str(ROOT / "screenshots"))
    add_binary_flag(ap)
    a = ap.parse_args()
    darkmux, _ = demo_binary(a.darkmux, ROOT)

    out = pathlib.Path(a.dir)
    home, fx = out / "demo-home", out / "fixtures"
    if not (home / "flows").exists():
        sys.exit(f"no demo world at {out} — run ./build.py first")
    hero = (fx / "machine" / "HERO").read_text().strip()
    demo_uids = set(json.loads((fx / "demo-uids.json").read_text()))

    # Claim the OUTER port before spawning anything. The daemon used to be
    # started first, so a port collision failed at `server_bind` with the
    # child already running and no handler left to reap it — one orphaned
    # daemon per failed start, silently holding an isolated home open.
    try:
        claim = socket.socket()
        claim.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        claim.bind(("127.0.0.1", a.port))
    except OSError as e:
        sys.exit(f"port {a.port} is not available ({e}). "
                 f"Stop the other listener, or pass --port.")
    claim.close()

    inner_port = free_port()
    env = without_retired_env(os.environ)
    env.update({
        "DARKMUX_HOME": str(home),
        "DARKMUX_FLOWS_DIR": str(home / "flows"),
        "DARKMUX_MACHINE_ID": hero,
        # Isolation, stated twice on purpose: the demo daemon must not reach
        # the operator's real coordination substrate, and must not write into
        # a real audit chain, even if the ambient shell exports both.
        "DARKMUX_REDIS_URL": "",
        "DARKMUX_AUDIT_DIR": "",
    })
    import atexit
    daemon = subprocess.Popen(
        [darkmux, "serve", "--port", str(inner_port)],
        env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    atexit.register(lambda: daemon.poll() is None and daemon.terminate())

    inner = f"http://127.0.0.1:{inner_port}"
    for _ in range(60):
        try:
            urllib.request.urlopen(inner + "/health", timeout=1).read()
            break
        except Exception:                                  # noqa: BLE001
            time.sleep(0.25)
    else:
        daemon.terminate()
        sys.exit("demo daemon did not come up")

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", a.port),
                                          make_handler(inner, fx, hero, demo_uids, home))
    print(f"demo world serving on http://localhost:{a.port}")
    print(f"  hero machine   {hero}")
    print(f"  daemon         {inner} (isolated home: {home})")
    print(f"  overridden     /machine/*, "
          f"{', '.join('/panel/' + p.stem for p in sorted(fx.glob('panel/*.json')))}")
    print("\n  lenses:")
    for name, frag in [("fleet", ""), ("machine", "#lens=machine"),
                       ("runs", "#lens=runs"), ("console", "#lens=console&panel=doctor")]:
        print(f"    {name:9s} http://localhost:{a.port}/{frag}")
    print("\nctrl-c to stop")

    def bye(*_):
        # The handler runs on the thread inside `serve_forever`, and
        # `shutdown()` waits for that loop to exit, so calling it here
        # deadlocks: SIGTERM left the server and its daemon running. Ask
        # from another thread; `serve_forever` then returns into `finally`.
        import threading
        threading.Thread(target=srv.shutdown, daemon=True).start()
    signal.signal(signal.SIGINT, bye)
    signal.signal(signal.SIGTERM, bye)
    try:
        srv.serve_forever()
    finally:
        daemon.terminate()


def error_body_self_test(leak):
    """An error the daemon answers is scrubbed like a 2xx body. Why: #3807."""
    import threading

    replies = {"/path": (404, "no run at /Users/someone/x"), "/flow/2026-01-01": (500, "cannot read /Users/someone/x"),
               "/leak": (404, f"owner {leak}"), "/plain": (404, "no such run")}

    class Inner(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            code, text = replies[self.path]
            self.send_response(code)
            self.send_header("Content-Type", "text/plain")
            self.end_headers()
            self.wfile.write(text.encode())

    def start(handler):
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        return srv, f"http://127.0.0.1:{srv.server_port}"

    def get(url):
        try:
            with urllib.request.urlopen(url, timeout=10) as r:
                return r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode()

    inner, inner_url = start(Inner)
    proxy, url = start(make_handler(inner_url, pathlib.Path("/nonexistent"), "demo", set(), pathlib.Path("/nonexistent")))
    try:
        assert get(url + "/plain") == (404, "no such run"), "a clean error keeps its status and text"
        for route, want in (("/path", 404), ("/flow/2026-01-01", 500)):
            code, text = get(url + route)
            assert code == want and "/Users/someone" not in text, f"{route}: an error body must be scrubbed, got {text!r}"
        code, text = get(url + "/leak")
        assert code == 502 and leak not in text, f"an error body the scrub cannot clear must be withheld, got {text!r}"
    finally:
        proxy.shutdown()
        inner.shutdown()


def self_test():
    """The three payload shapes the scrub backstop must get right."""
    Handler = make_handler("http://127.0.0.1:1", {}, "demo", set(), pathlib.Path("/nonexistent"))
    scrubber = Handler._scrub_passthrough
    leak = "someone@example.com"
    panel = json.dumps({"panel": "x", "ansi_text": f"hi {leak}", "stderr_tail": ""}).encode()
    out = json.loads(scrubber(None, panel))
    assert leak not in json.dumps(out) and "withheld" in out["ansi_text"], "panel payload must be blanked"
    dict_route = json.dumps({"runs": [{"id": "r1", "dir": f"/x/{leak}"}]}).encode()
    try:
        scrubber(None, dict_route)
        raise AssertionError("a non-panel payload carrying a sentinel must be refused, not forwarded")
    except RuntimeError as e:
        assert "withheld" in str(e)
    list_route = json.dumps([{"note": leak}]).encode()
    try:
        scrubber(None, list_route)
        raise AssertionError("a list payload carrying a sentinel must be refused")
    except RuntimeError:
        pass
    clean = json.dumps({"runs": [{"id": "r1", "dir": "/home/demo/darkmux"}]}).encode()
    assert json.loads(scrubber(None, clean)) == json.loads(clean), "a clean payload passes through unchanged"
    error_body_self_test(leak)
    print("serve.py self-test: all checks passed")


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        self_test()
        sys.exit(0)
    main()
