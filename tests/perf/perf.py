#!/usr/bin/env python3
"""Measures the performance targets of stage 1 (target T-4).

It starts a real Hub with the testing-only `process` backend in a scratch
directory, deploys fixtures with the real CLI, and measures:

  overhead   what the proxy adds to a request (oha, FastAPI fixture)
  websocket  what the proxy adds to a WebSocket message (Shiny for Python
             fixture, and the echo of the scale fixture)
  cold       the first request to a space that had scaled to zero, and how
             exactly the idle timer fired
  deploy     a deployment that reuses its environment
  scale      many instances of the scale fixture, many WebSockets through
             the proxy, the Hub's memory, and the time until the Hub
             routes again after it was killed and started

Nothing here is a gate. The numbers go to a JSON file; the ones recorded
for a release are in docs/performance.md.

Run it from the repository with the release binaries built:

    cargo build --release -p openseat-hub -p openseat-cli
    uv run --with websockets tests/perf/perf.py --out results.json

Needs uv, Python 3.11 or later, `oha` on the PATH, and a network that
reaches the Python package index for the first environment builds.
"""

import argparse
import asyncio
import glob
import http.client
import json
import os
import platform
import resource
import shutil
import signal
import statistics
import subprocess
import sys
import time
from pathlib import Path

import websockets
from websockets.asyncio.client import connect, unix_connect

REPO = Path(__file__).resolve().parents[2]
FIXTURES = REPO / "crates/openseat-hub/tests/fixtures"
SCALE_FIXTURE = Path(__file__).resolve().parent / "fixtures/scale"
HUB_HOST = "localhost"
DOMAIN = "apps.test"
ADMIN_PASSWORD = "correct horse battery staple"


def log(text):
    print(f"[perf {time.strftime('%H:%M:%S')}] {text}", file=sys.stderr, flush=True)


def percentile(values, q):
    """The q-th percentile (0 to 100) of a list, nearest rank."""
    ordered = sorted(values)
    rank = max(1, round(q / 100 * len(ordered)))
    return ordered[rank - 1]


def summary_ms(seconds):
    """Median, 90th, 99th percentile and maximum of durations, in ms."""
    return {
        "n": len(seconds),
        "p50_ms": round(statistics.median(seconds) * 1000, 3),
        "p90_ms": round(percentile(seconds, 90) * 1000, 3),
        "p99_ms": round(percentile(seconds, 99) * 1000, 3),
        "max_ms": round(max(seconds) * 1000, 3),
    }


def raise_fd_limit():
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    return hard


class Hub:
    """A Hub in a scratch directory, and the CLI signed in as its admin."""

    def __init__(self, work, bin_dir, max_instances):
        self.work = Path(work)
        self.bin = Path(bin_dir)
        self.port = self._free_port()
        self.child = None
        self.token = None
        uv = shutil.which("uv")
        # Not `sys.executable`: under `uv run` that is a throwaway
        # environment, and the Hub needs an interpreter that stays.
        python = os.path.realpath(shutil.which("python3"))
        version = subprocess.run(
            [python, "-c", "import platform; print(platform.python_version())"],
            capture_output=True, text=True, check=True).stdout.strip()
        self.work.mkdir(parents=True)
        (self.work / "hub.toml").write_text(f"""
[server]
hub_host = "{HUB_HOST}"
listen = "127.0.0.1:{self.port}"
data_dir = "{self.work}/data"
keys_dir = "{self.work}/keys"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "{DOMAIN}"

[limits]
max_instances = {max_instances}
host_instances = {max_instances * 8 + 50}

[tools]
uv = "{uv}"

[[interpreters.python]]
version = "{version}"
path = "{python}"

[[backends]]
name = "testing"
kind = "process"
default = true
""")

    @staticmethod
    def _free_port():
        import socket
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    @property
    def origin(self):
        return f"http://{HUB_HOST}:{self.port}"

    def space_host(self, space):
        return f"{space}.{DOMAIN}:{self.port}"

    def operator(self, *args):
        return subprocess.run(
            [self.bin / "openseat-hub", *args, "--config", self.work / "hub.toml"],
            capture_output=True, text=True, check=True).stdout

    def start(self):
        """Starts `openseat-hub serve`. Returns the moment it was started."""
        log_file = open(self.work / "hub.log", "ab")
        started = time.monotonic()
        self.child = subprocess.Popen(
            [self.bin / "openseat-hub", "serve", "--config", self.work / "hub.toml"],
            stdin=subprocess.DEVNULL, stdout=log_file, stderr=log_file,
            preexec_fn=raise_fd_limit)
        return started

    def wait_api(self, limit=60.0):
        deadline = time.monotonic() + limit
        while time.monotonic() < deadline:
            try:
                if self.request("GET", HUB_HOST, "/api/v1/meta")[0] == 200:
                    return time.monotonic()
            except OSError:
                pass
            if self.child.poll() is not None:
                raise RuntimeError("the Hub ended:\n" + (self.work / "hub.log").read_text()[-3000:])
            time.sleep(0.005)
        raise RuntimeError("the Hub did not answer")

    def kill(self):
        self.child.send_signal(signal.SIGKILL)
        self.child.wait()

    def rss_mib(self):
        for line in Path(f"/proc/{self.child.pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return round(int(line.split()[1]) / 1024, 1)

    def open_fds(self):
        return len(os.listdir(f"/proc/{self.child.pid}/fd"))

    def cli(self, *args, cwd=None, stdin=None, check=True):
        env = {k: v for k, v in os.environ.items()
               if k.lower() not in ("http_proxy", "https_proxy", "all_proxy")
               and not k.startswith("OPENSEAT_")}
        env["OPENSEAT_CONFIG_DIR"] = str(self.work / "cli")
        done = subprocess.run([self.bin / "openseat", *args], cwd=cwd, input=stdin,
                              capture_output=True, text=True, env=env)
        if check and done.returncode != 0:
            raise RuntimeError(f"openseat {' '.join(map(str, args))} failed:\n{done.stdout}\n{done.stderr}")
        return done

    def sign_in(self):
        otp = self.operator("init-admin").strip()
        self.start()
        self.wait_api()
        self.cli("login", "--server", self.origin, "--username", "admin",
                 "--password-stdin", "--admin", stdin=f"{otp}\n{ADMIN_PASSWORD}\n")
        config = (self.work / "cli/config.toml").read_text()
        self.token = next(line.split('"')[1] for line in config.splitlines()
                          if line.strip().startswith("token = "))

    def request(self, method, host, path, headers=None, timeout=120.0):
        """One request on a new connection. Returns (status, body)."""
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)
        try:
            all_headers = {"Host": host if ":" in host else f"{host}:{self.port}"}
            all_headers.update(headers or {})
            connection.request(method, path, headers=all_headers)
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def space_get(self, space, path="/"):
        return self.request("GET", self.space_host(space), path,
                            {"Authorization": f"Bearer {self.token}"})

    def api(self, path):
        status, body = self.request("GET", HUB_HOST, path,
                                    {"Authorization": f"Bearer {self.token}"})
        if status != 200:
            raise RuntimeError(f"GET {path}: {status} {body[:300]}")
        return json.loads(body)

    def instances(self, space, states=("ready",)):
        items = self.api(f"/api/v1/spaces/{space}/instances")["items"]
        return [i for i in items if i["state"] in states]

    def deploy(self, fixture_dir, space, kind, capacity, session=None):
        """Copies a fixture into a project, writes its file and deploys.
        Returns the seconds the deployment took."""
        project = self.work / "projects" / space
        if not project.exists():
            shutil.copytree(fixture_dir, project,
                            ignore=shutil.ignore_patterns(".venv", "__pycache__"))
        lines = ["schema_version = 1", "", "[space]", f'name = "{space}"', f'type = "{kind}"']
        lines += ["", "[capacity]"] + [f"{k} = {json.dumps(v)}" for k, v in capacity.items()]
        if session:
            lines += ["", "[session]"] + [f"{k} = {json.dumps(v)}" for k, v in session.items()]
        (project / "openseat.toml").write_text("\n".join(lines) + "\n")
        began = time.monotonic()
        self.cli("deploy", cwd=project)
        return time.monotonic() - began

    def socket_of(self, instance_id):
        """The Unix socket of an instance, for requests that go round the
        proxy. With the `process` backend the Hub's own user can open it."""
        found = [p for p in glob.glob(f"{self.work}/data/**/{instance_id}/**", recursive=True)
                 if Path(p).is_socket()]
        if len(found) != 1:
            raise RuntimeError(f"expected one socket for {instance_id}, found {found}")
        return found[0]

    def cleanup(self):
        if self.child and self.child.poll() is None:
            self.kill()
        # Instances outlive the Hub by design; theirs are the processes
        # whose command line names the scratch directory.
        subprocess.run(["pkill", "-9", "-f", f"{self.work}/"], check=False)
        subprocess.run(["chmod", "-R", "u+w", str(self.work)], check=False)


# ---------------------------------------------------------------------------
# Request overhead.

def oha(url, seconds, connections, rate, host=None, unix_socket=None, token=None,
        keepalive=True):
    command = ["oha", "--no-tui", "--output-format", "json", "-z", f"{seconds}s",
               "-c", str(connections), "--wait-ongoing-requests-after-deadline"]
    if rate:
        command += ["-q", str(rate), "--latency-correction"]
    if host:
        command += ["--host", host]
    if unix_socket:
        command += ["--unix-socket", unix_socket]
    if token:
        command += ["-H", f"Authorization: Bearer {token}"]
    if not keepalive:
        command += ["--disable-keepalive"]
    env = {k: v for k, v in os.environ.items()
           if k.lower() not in ("http_proxy", "https_proxy", "all_proxy")}
    done = subprocess.run(command + [url], capture_output=True, text=True, check=True, env=env)
    result = json.loads(done.stdout)
    percentiles = result["latencyPercentiles"]
    return {
        "requests_per_s": round(result["summary"]["requestsPerSec"], 1),
        "success_rate": result["summary"]["successRate"],
        "status_codes": result["statusCodeDistribution"],
        "p50_ms": round(percentiles["p50"] * 1000, 3),
        "p90_ms": round(percentiles["p90"] * 1000, 3),
        "p99_ms": round(percentiles["p99"] * 1000, 3),
    }


def measure_overhead(hub, seconds):
    space = "perf-api"
    hub.deploy(FIXTURES / "fastapi", space, "fastapi",
               {"min_instances": 1, "max_instances": 1, "slots_per_instance": 100})
    assert hub.space_get(space)[0] == 200
    socket_path = hub.socket_of(hub.instances(space)[0]["id"])
    proxy_url = f"http://127.0.0.1:{hub.port}/"
    out = {"fixture": "fastapi", "seconds_per_run": seconds, "runs": []}
    # A fixed rate well below what one instance can do, so that the
    # latency is the path's and not a queue's.
    for connections, rate in ((1, 100), (8, 400)):
        direct = oha("http://localhost/", seconds, connections, rate, unix_socket=socket_path)
        direct_new = oha("http://localhost/", seconds, connections, rate,
                         unix_socket=socket_path, keepalive=False)
        proxied = oha(proxy_url, seconds, connections, rate,
                      host=hub.space_host(space), token=hub.token)
        out["runs"].append({
            "connections": connections,
            "requests_per_s_asked": rate,
            "direct_keepalive": direct,
            "direct_new_connection_each": direct_new,
            "through_proxy": proxied,
            "overhead_p50_ms": round(proxied["p50_ms"] - direct["p50_ms"], 3),
            "overhead_p99_ms": round(proxied["p99_ms"] - direct["p99_ms"], 3),
            "overhead_vs_new_connection_p50_ms": round(proxied["p50_ms"] - direct_new["p50_ms"], 3),
            "overhead_vs_new_connection_p99_ms": round(proxied["p99_ms"] - direct_new["p99_ms"], 3),
        })
        log(f"overhead c={connections}: {out['runs'][-1]['overhead_p50_ms']} ms median, "
            f"{out['runs'][-1]['overhead_p99_ms']} ms p99")
    # As fast as it goes, for the record of what the path can carry.
    out["unthrottled_32_connections"] = {
        "direct_keepalive": oha("http://localhost/", seconds, 32, None, unix_socket=socket_path),
        "through_proxy": oha(proxy_url, seconds, 32, None,
                             host=hub.space_host(space), token=hub.token),
    }
    return out


# ---------------------------------------------------------------------------
# WebSockets.

def ws_proxy(hub, space, path):
    """Opens a WebSocket through the proxy, as an API client with a token.
    The address names the space, which no resolver knows, so the
    connection to this machine is made here and handed over."""
    import socket
    raw = socket.create_connection(("127.0.0.1", hub.port), timeout=60)
    raw.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    raw.setblocking(False)
    return connect(f"ws://{hub.space_host(space)}{path}", sock=raw,
                   additional_headers={"Authorization": f"Bearer {hub.token}"},
                   proxy=None, open_timeout=60, max_size=None)


def ws_direct(socket_path, path):
    return unix_connect(socket_path, f"ws://localhost{path}", open_timeout=60, max_size=None)


async def shiny_answer(socket, wanted):
    while True:
        message = json.loads(await socket.recv())
        if message.get("values", {}).get("answer") == wanted:
            return


async def shiny_round_trips(opener, count):
    """Changes the input `count` times and times each until the value the
    application computed from it is back."""
    async with opener() as socket:
        await socket.send(json.dumps({"method": "init", "data": {
            "n": 6, ".clientdata_output_answer_hidden": False}}))
        await shiny_answer(socket, "computed:42")
        times = []
        for i in range(count):
            n = 100 + i
            began = time.perf_counter()
            await socket.send(json.dumps({"method": "update", "data": {"n": n}}))
            await shiny_answer(socket, f"computed:{n * 7}")
            times.append(time.perf_counter() - began)
        return times


async def echo_round_trips(opener, count):
    async with opener() as socket:
        times = []
        for i in range(count):
            began = time.perf_counter()
            await socket.send(f"m{i}")
            assert await socket.recv() == f"m{i}"
            times.append(time.perf_counter() - began)
        return times


async def measure_websocket(hub, messages):
    out = {"messages_per_connection": messages}
    space = "perf-shiny"
    # Every connection here is one user's, and each is a session that
    # keeps its slot for a while after it closes: room for all of them.
    hub.deploy(FIXTURES / "shiny-python", space, "shiny-python",
               {"min_instances": 1, "max_instances": 1, "slots_per_instance": 100},
               session={"max_sessions_per_user": 100})
    assert hub.space_get(space)[0] == 200
    socket_path = hub.socket_of(hub.instances(space)[0]["id"])
    for label, sessions in (("one_session", 1), ("ten_sessions_at_once", 10)):
        # Direct and proxied in turn, twice, so that a busy moment of the
        # machine does not fall on one of them only.
        direct, proxied = [], []
        for _ in range(2):
            for times in await asyncio.gather(*[
                    shiny_round_trips(lambda: ws_direct(socket_path, "/websocket/"), messages)
                    for _ in range(sessions)]):
                direct += times
            for times in await asyncio.gather(*[
                    shiny_round_trips(lambda: ws_proxy(hub, space, "/websocket/"), messages)
                    for _ in range(sessions)]):
                proxied += times
        d, p = summary_ms(direct), summary_ms(proxied)
        out[f"shiny_{label}"] = {
            "direct": d, "through_proxy": p,
            "added_p50_ms": round(p["p50_ms"] - d["p50_ms"], 3),
            "added_p99_ms": round(p["p99_ms"] - d["p99_ms"], 3),
        }
        log(f"websocket shiny {label}: +{out[f'shiny_{label}']['added_p50_ms']} ms median")

    space = "perf-echo"
    hub.deploy(SCALE_FIXTURE, space, "fastapi",
               {"min_instances": 1, "max_instances": 1, "slots_per_instance": 100})
    socket_path = hub.socket_of(hub.instances(space)[0]["id"])
    direct, proxied = [], []
    for _ in range(2):
        direct += await echo_round_trips(lambda: ws_direct(socket_path, "/ws"), messages * 5)
        proxied += await echo_round_trips(lambda: ws_proxy(hub, space, "/ws"), messages * 5)
    d, p = summary_ms(direct), summary_ms(proxied)
    out["echo_one_connection"] = {
        "direct": d, "through_proxy": p,
        "added_p50_ms": round(p["p50_ms"] - d["p50_ms"], 3),
        "added_p99_ms": round(p["p99_ms"] - d["p99_ms"], 3),
    }
    log(f"websocket echo: +{out['echo_one_connection']['added_p50_ms']} ms median")
    return out


# ---------------------------------------------------------------------------
# Scale to zero, the idle timer, and a deployment that reuses its environment.

def measure_cold_start(hub, rounds, idle_s):
    out = {"idle_timeout_s": idle_s, "rounds": rounds}
    for label, fixture, kind in (("fastapi", FIXTURES / "fastapi", "fastapi"),
                                 ("scale_fixture", SCALE_FIXTURE, "fastapi")):
        space = f"perf-cold-{label.split('_')[0]}"
        hub.deploy(fixture, space, kind,
                   {"min_instances": 0, "max_instances": 1, "idle_timeout": f"{idle_s}s"})
        cold, timer_error, warm = [], [], []
        for _ in range(rounds):
            # A request, then silence until the instance is gone.
            assert hub.space_get(space)[0] == 200
            for _ in range(20):
                began = time.perf_counter()
                assert hub.space_get(space)[0] == 200
                warm.append(time.perf_counter() - began)
            last = time.monotonic()
            while hub.instances(space, ("ready", "starting", "draining")):
                if time.monotonic() - last > idle_s + 60:
                    raise RuntimeError(f"{space} did not scale to zero")
                time.sleep(0.05)
            timer_error.append(time.monotonic() - last - idle_s)
            time.sleep(1.0)
            began = time.perf_counter()
            status, _ = hub.space_get(space)
            cold.append(time.perf_counter() - began)
            assert status == 200, status
        out[label] = {
            "first_request_after_scale_to_zero": summary_ms(cold),
            "cold_ms_each": [round(c * 1000) for c in cold],
            "warm_request": summary_ms(warm),
            # Seen by polling every 50 ms, so each value is up to 50 ms
            # and one API call late.
            "instance_gone_after_idle_timeout_plus_s": [round(e, 2) for e in timer_error],
        }
        log(f"cold start {label}: {out[label]['cold_ms_each']} ms")
    return out


def measure_deploy(hub, rounds):
    """Deploys a changed file with an unchanged lockfile: the environment
    is reused, so this is upload, plan, start and activate."""
    space = "perf-api"
    project = hub.work / "projects" / space
    totals, first_lines = [], []
    for i in range(rounds):
        with open(project / "main.py", "a") as source:
            source.write(f"\n# change {i}\n")
        env = {k: v for k, v in os.environ.items()
               if k.lower() not in ("http_proxy", "https_proxy", "all_proxy")
               and not k.startswith("OPENSEAT_")}
        env["OPENSEAT_CONFIG_DIR"] = str(hub.work / "cli")
        began = time.monotonic()
        child = subprocess.Popen([hub.bin / "openseat", "deploy"], cwd=project, env=env,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        first = None
        lines = []
        for line in child.stdout:
            if first is None and line.strip():
                first = time.monotonic() - began
            lines.append(line)
        assert child.wait() == 0, "".join(lines)
        totals.append(time.monotonic() - began)
        first_lines.append(first)
        assert any("nothing is built" in line for line in lines), "".join(lines)
    return {
        "rounds": rounds,
        "whole_deploy_s": [round(t, 2) for t in totals],
        "first_output_line_s": [round(t, 3) for t in first_lines],
    }


# ---------------------------------------------------------------------------
# Many instances, many WebSockets, and a restart.

async def measure_scale(hub, spaces, per_space, sockets_total):
    instances_total = spaces * per_space
    out = {"spaces": spaces, "instances_per_space": per_space, "instances": instances_total}
    names = [f"perf-scale-{i}" for i in range(spaces)]
    per_instance = max(1, -(-sockets_total // instances_total))
    out["hub_rss_mib_before"] = hub.rss_mib()
    began = time.monotonic()
    for name in names:
        hub.deploy(SCALE_FIXTURE, name, "fastapi",
                   {"min_instances": per_space, "max_instances": per_space,
                    "slots_per_instance": per_instance + 2})
    while True:
        ready = sum(len(hub.instances(name)) for name in names)
        if ready >= instances_total:
            break
        if time.monotonic() - began > 1800:
            raise RuntimeError(f"only {ready} of {instances_total} instances became ready")
        time.sleep(1.0)
    out["seconds_to_start_all"] = round(time.monotonic() - began, 1)
    out["hub_rss_mib_with_instances"] = hub.rss_mib()
    log(f"scale: {instances_total} instances ready after {out['seconds_to_start_all']} s")
    before = {name: sorted(i["id"] for i in hub.instances(name)) for name in names}

    # WebSockets through the proxy, spread over the spaces.
    opened = []
    failed = 0
    began = time.monotonic()
    gate = asyncio.Semaphore(64)

    async def open_one(index):
        nonlocal failed
        async with gate:
            try:
                socket = await ws_proxy(hub, names[index % spaces], "/ws")
                await socket.send("hello")
                assert await socket.recv() == "hello"
                opened.append(socket)
            except Exception as error:  # counted, and reported with the result
                failed += 1
                if failed <= 3:
                    log(f"a WebSocket did not open: {error!r}")

    await asyncio.gather(*[open_one(i) for i in range(sockets_total)])
    out["websockets"] = {
        "asked": sockets_total, "open": len(opened), "failed": failed,
        "seconds_to_open": round(time.monotonic() - began, 1),
    }
    await asyncio.sleep(2)
    out["hub_rss_mib_with_instances_and_websockets"] = hub.rss_mib()
    out["hub_open_file_descriptors"] = hub.open_fds()
    # A message on every open connection, one after another, while all
    # the others are open and idle.
    times = []
    for socket in opened[:: max(1, len(opened) // 500)]:
        began = time.perf_counter()
        await socket.send("ping")
        assert await socket.recv() == "ping"
        times.append(time.perf_counter() - began)
    if times:
        out["websockets"]["echo_while_all_open"] = summary_ms(times)
    used = {}
    for name in names:
        for instance in hub.api(f"/api/v1/spaces/{name}/instances")["items"]:
            used[instance["id"]] = instance.get("slots_in_use", instance.get("slots_used"))
    out["websockets"]["instances_holding_connections"] = sum(1 for v in used.values() if v)
    log(f"scale: {len(opened)} WebSockets open, Hub at "
        f"{out['hub_rss_mib_with_instances_and_websockets']} MiB")

    # The restart: the Hub is killed with every connection open, and
    # started again. The instances are not touched.
    hub.kill()
    for socket in opened:
        socket.transport.abort() if socket.transport else None
    started = hub.start()
    api_at = hub.wait_api()
    routed = {}
    deadline = started + 300
    pending = list(names)
    while pending and time.monotonic() < deadline:
        for name in list(pending):
            try:
                status, body = hub.space_get(name)
            except OSError:
                continue
            if status == 200 and body.startswith(b"scale "):
                routed[name] = time.monotonic() - started
                pending.remove(name)
        time.sleep(0.005)
    after = {name: sorted(i["id"] for i in hub.instances(name)) for name in names}
    # One answer from each space shows that routing works, not that every
    # instance was adopted. So: two WebSockets for each instance, opened
    # together, each asking its instance who it is. Requests go to the
    # instance with the most free slots, so they spread over all of them.
    reached = set()

    async def who(name):
        async with gate:
            async with ws_proxy(hub, name, "/ws") as socket:
                await socket.send("who")
                reached.add((await socket.recv()).removeprefix("scale "))

    began = time.monotonic()
    await asyncio.gather(*[who(name) for name in names for _ in range(2 * per_space)])
    known = {i for ids in before.values() for i in ids}
    out["restart"] = {
        "api_answers_after_s": round(api_at - started, 3),
        "first_space_routed_after_s": round(min(routed.values()), 3) if routed else None,
        "every_space_routed_after_s": round(max(routed.values()), 3) if not pending else None,
        "spaces_not_routed": pending,
        "instances_before": sum(len(v) for v in before.values()),
        "instances_adopted": sum(len(set(before[n]) & set(after[n])) for n in names),
        "instances_after": sum(len(v) for v in after.values()),
        "instances_reached_through_proxy_after_restart": len(reached & known),
        "seconds_to_reach_them": round(time.monotonic() - began, 2),
        "hub_rss_mib_after_restart": hub.rss_mib(),
    }
    log(f"restart: routing again after {out['restart']['every_space_routed_after_s']} s, "
        f"{out['restart']['instances_adopted']} of {instances_total} instances adopted")
    return out


def machine():
    cpu = next((line.split(":", 1)[1].strip()
                for line in Path("/proc/cpuinfo").read_text().splitlines()
                if line.startswith("model name")), "unknown")
    memory_kib = int(Path("/proc/meminfo").read_text().split()[1])
    release = dict(line.split("=", 1) for line in Path("/etc/os-release").read_text().splitlines()
                   if "=" in line)
    return {
        "cpu": cpu,
        "cores": os.cpu_count(),
        "memory_gib": round(memory_kib / 1024 / 1024, 1),
        "os": release.get("PRETTY_NAME", "").strip('"'),
        "kernel": platform.release(),
        "python": platform.python_version(),
        "uv": subprocess.run(["uv", "--version"], capture_output=True, text=True).stdout.strip(),
        "oha": subprocess.run(["oha", "--version"], capture_output=True, text=True).stdout.strip(),
        "load_average_at_start": os.getloadavg(),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--out", default="perf-results.json")
    parser.add_argument("--bin-dir", default=str(REPO / "target/release"))
    parser.add_argument("--work", default=None,
                        help="scratch directory; short, because socket paths are limited")
    parser.add_argument("--only", default="overhead,websocket,cold,deploy,scale")
    parser.add_argument("--seconds", type=int, default=20, help="length of each oha run")
    parser.add_argument("--spaces", type=int, default=4)
    parser.add_argument("--instances-per-space", type=int, default=50)
    parser.add_argument("--websockets", type=int, default=5000)
    parser.add_argument("--keep", action="store_true", help="leave the scratch directory")
    args = parser.parse_args()

    wanted = args.only.split(",")
    work = args.work or f"/tmp/osperf{os.getpid()}"
    raise_fd_limit()
    hub = Hub(work, args.bin_dir, max(args.instances_per_space, 20))
    results = {
        "machine": machine(),
        "hub_version": subprocess.run([Path(args.bin_dir) / "openseat-hub", "--version"],
                                      capture_output=True, text=True).stdout.strip(),
        "backend": "process (testing only)",
    }
    try:
        hub.sign_in()
        if "overhead" in wanted:
            results["overhead"] = measure_overhead(hub, args.seconds)
        if "websocket" in wanted:
            results["websocket"] = asyncio.run(measure_websocket(hub, 200))
        if "cold" in wanted:
            results["cold_start"] = measure_cold_start(hub, 5, 5)
        if "deploy" in wanted:
            if "overhead" not in wanted:
                hub.deploy(FIXTURES / "fastapi", "perf-api", "fastapi",
                           {"min_instances": 1, "max_instances": 1})
            results["deploy_reusing_environment"] = measure_deploy(hub, 5)
        if "scale" in wanted:
            results["scale"] = asyncio.run(measure_scale(
                hub, args.spaces, args.instances_per_space, args.websockets))
        results["machine"]["load_average_at_end"] = os.getloadavg()
    finally:
        Path(args.out).write_text(json.dumps(results, indent=2) + "\n")
        log(f"results written to {args.out}")
        hub.cleanup()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
