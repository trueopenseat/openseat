#!/usr/bin/env python3
"""Light, continuous load on a Hub, for tests/soak/soak.sh.

    load.py --target target.json deploy            deploy the fixtures
    load.py --target target.json run --seconds N [--speed F] [--no-restarts]
                                                   drive the load
    load.py --target target.json delete            delete the spaces

Four spaces: the FastAPI, Shiny for Python and Streamlit fixtures of the
acceptance tests, each with one instance kept running, and the FastAPI
fixture once more as a space that scales to zero. `run` does, until the
time is over, what the acceptance tests do one at a time:

  requests     HTTP requests to every space, a few each second
  sessions     WebSocket sessions that open, work and close: Shiny
               (a value computed and returned) and Streamlit (its stream)
  redeploy     a changed source file deployed, the fixtures in turn
  settings     `openseat settings set launch.env.GREETING=...` on the
               FastAPI space, and the new value seen in its answer
  cold         the idle space is left alone until it has no instance,
               then asked again: a cold start
  restart      the Hub is restarted three times in the first third of the
               run, and every space must answer again. The rest of the
               run has no restart, so that the Hub's memory can be judged
               over one long life of one process.

Redeploys, settings changes, cold starts and restarts take turns, so that
a restart never interrupts a deployment: that would be a failure by
design (`deploy.interrupted`), not a finding. Requests and sessions run
through all of them. What fails while the Hub is being restarted is
counted apart and is not a failure of the run.

Needs the `websockets` package: `uv run --with websockets load.py ...`.
"""

import argparse
import asyncio
import http.client
import json
import os
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path

from websockets.asyncio.client import connect

REPO = Path(__file__).resolve().parents[2]
FIXTURES = REPO / "crates/openseat-hub/tests/fixtures"

API = "soak-fastapi"
SHINY = "soak-shiny"
STREAMLIT = "soak-streamlit"
COLD = "soak-cold"
# How long the idle space waits before it stops its instance.
COLD_IDLE_S = 15

# name: (fixture, type, [capacity], [session])
# Short timeouts, so that what a redeploy or a closed session leaves is
# gone within the run and not half an hour later: an instance of a
# replaced version, a session nobody uses.
STEADY = {"min_instances": 1, "max_instances": 2, "slots_per_instance": 100,
          "drain_timeout": "30s"}
SESSIONS = {"session_idle_timeout": "30s", "max_sessions_per_user": 200}
SPACES = {
    API: ("fastapi", "fastapi", STEADY, None),
    SHINY: ("shiny-python", "shiny-python", STEADY, SESSIONS),
    STREAMLIT: ("streamlit", "streamlit", STEADY, SESSIONS),
    COLD: ("fastapi", "fastapi",
           {"min_instances": 0, "max_instances": 1, "idle_timeout": f"{COLD_IDLE_S}s"}, None),
}
# The file of each fixture that a redeploy changes.
SOURCE = {API: "main.py", SHINY: "app.py", STREAMLIT: "app.py"}


def log(text):
    print(f"[soak {time.strftime('%H:%M:%S')}] {text}", file=sys.stderr, flush=True)


class Target:
    """The Hub under test, as soak.sh described it."""

    def __init__(self, path):
        described = json.loads(Path(path).read_text())
        self.backend = described["backend"]
        self.origin = described["origin"]
        self.port = described["port"]
        self.domain = described["domain"]
        self.cli_path = described["cli"]
        self.config_dir = described["config_dir"]
        self.restart_command = described["restart_command"]
        self.projects = Path(described["projects_dir"])
        config = (Path(self.config_dir) / "config.toml").read_text()
        self.token = next(line.split('"')[1] for line in config.splitlines()
                          if line.strip().startswith("token = "))

    def space_host(self, space):
        return f"{space}.{self.domain}:{self.port}"

    def cli(self, *args, cwd=None):
        env = {k: v for k, v in os.environ.items()
               if k.lower() not in ("http_proxy", "https_proxy", "all_proxy")
               and not k.startswith("OPENSEAT_")}
        env["OPENSEAT_CONFIG_DIR"] = self.config_dir
        done = subprocess.run([self.cli_path, *args], cwd=cwd, capture_output=True,
                              text=True, env=env, timeout=1800)
        if done.returncode != 0:
            raise RuntimeError(
                f"openseat {' '.join(map(str, args))} failed:\n{done.stdout}\n{done.stderr}")
        return done.stdout

    def request(self, host, path, timeout=60.0):
        """One request on a new connection. Returns (status, body)."""
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)
        try:
            connection.request("GET", path, headers={
                "Host": host, "Authorization": f"Bearer {self.token}"})
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def space_get(self, space, path="/"):
        return self.request(self.space_host(space), path)

    def api(self, path):
        status, body = self.request(f"localhost:{self.port}", path)
        if status != 200:
            raise RuntimeError(f"GET {path}: {status} {body[:300]!r}")
        return json.loads(body)

    def instances(self, space):
        items = self.api(f"/api/v1/spaces/{space}/instances")["items"]
        return [i for i in items if i["state"] in ("ready", "starting", "draining")]

    def websocket(self, space, path, **options):
        """A WebSocket through the proxy, as an API client with a token.
        The address names the space, which no resolver knows, so the
        connection to this machine is made here and handed over."""
        raw = socket.create_connection(("127.0.0.1", self.port), timeout=60)
        raw.setblocking(False)
        return connect(f"ws://{self.space_host(space)}{path}", sock=raw,
                       additional_headers={"Authorization": f"Bearer {self.token}"},
                       proxy=None, open_timeout=60, max_size=None, **options)

    def write_project(self, space):
        fixture, kind, capacity, session = SPACES[space]
        project = self.projects / space
        if not project.exists():
            shutil.copytree(FIXTURES / fixture, project,
                            ignore=shutil.ignore_patterns(".venv", "__pycache__"))
        lines = ["schema_version = 1", "", "[space]", f'name = "{space}"', f'type = "{kind}"']
        lines += ["", "[capacity]"] + [f"{k} = {json.dumps(v)}" for k, v in capacity.items()]
        if session:
            lines += ["", "[session]"] + [f"{k} = {json.dumps(v)}" for k, v in session.items()]
        (project / "openseat.toml").write_text("\n".join(lines) + "\n")
        return project

    def deploy(self, space):
        # --wait: queue behind a rollout that a settings change started.
        self.cli("deploy", "--wait", cwd=self.write_project(space))

    def wait_serving(self, space, limit=180.0):
        deadline = time.monotonic() + limit
        while True:
            try:
                status, body = self.space_get(space)
                if status == 200:
                    return body
            except OSError:
                status = "no connection"
            if time.monotonic() > deadline:
                raise RuntimeError(f"{space} does not serve within {limit:.0f} s: {status}")
            time.sleep(0.5)


# ---------------------------------------------------------------------------

class Counts:
    """What was done, and what failed when nothing excused it."""

    def __init__(self):
        self.done = {}
        self.failed = {}
        self.during_restart = {}
        self.examples = []

    def ok(self, kind):
        self.done[kind] = self.done.get(kind, 0) + 1

    def fail(self, kind, error, restarting):
        book = self.during_restart if restarting else self.failed
        book[kind] = book.get(kind, 0) + 1
        if not restarting and len(self.examples) < 40:
            self.examples.append(f"{time.strftime('%H:%M:%S')} {kind}: {error!r}"[:500])
            log(f"FAILED {kind}: {error!r}"[:500])

    def as_json(self):
        return {"done": self.done, "failed": self.failed,
                "failed_while_the_hub_restarted": self.during_restart,
                "first_failures": self.examples}


class Load:
    def __init__(self, target, seconds, out, speed=1.0, restarts=True):
        self.target = target
        self.seconds = seconds
        self.speed = speed
        self.out = out
        self.counts = Counts()
        self.began = time.monotonic()
        self.end = self.began + seconds
        # One of redeploy, settings, cold and restart at a time.
        self.turn = asyncio.Lock()
        self.restarting = False
        # Requests in flight when a restart begins end after it; they
        # are excused for a short time after the Hub is back.
        self.excused_until = 0.0
        self.round = 0
        self.greeting = "hello"
        # How often each thing happens: more often in a short run, so
        # that a short run does all of them several times.
        self.redeploy_every = min(600.0, max(60.0, seconds / 20)) / speed
        self.settings_every = min(900.0, max(100.0, seconds / 12)) / speed
        self.cold_every = min(300.0, max(60.0, seconds / 30)) / speed
        self.restart_at = [seconds * k / 9 for k in (1, 2, 3)] if restarts else []

    def excused(self):
        return self.restarting or time.monotonic() < self.excused_until

    def left(self):
        return self.end - time.monotonic()

    async def pause(self, seconds):
        await asyncio.sleep(max(0.0, min(seconds, self.left())))

    # --- requests ----------------------------------------------------------

    async def requests(self, space, path, every, check):
        kind = f"http {space}"
        while self.left() > 0:
            excused = self.excused()
            try:
                status, body = await asyncio.to_thread(self.target.space_get, space, path)
                if status != 200 or not check(body):
                    raise RuntimeError(f"status {status}, body {body[:200]!r}")
                self.counts.ok(kind)
            except Exception as error:  # counted; the verdict decides
                self.counts.fail(kind, error, excused or self.excused())
            await self.pause(every)

    # --- sessions ----------------------------------------------------------

    async def shiny_session(self):
        async def answer(connection, wanted):
            while True:
                message = json.loads(await connection.recv())
                if message.get("values", {}).get("answer") == wanted:
                    return

        async with self.target.websocket(SHINY, "/websocket/") as connection:
            await connection.send(json.dumps({"method": "init", "data": {
                "n": 6, ".clientdata_output_answer_hidden": False}}))
            await answer(connection, "computed:42")
            for n in (7, 8, 9):
                await connection.send(json.dumps({"method": "update", "data": {"n": n}}))
                await answer(connection, f"computed:{n * 7}")

    async def streamlit_session(self):
        # The stream a Streamlit page opens. The first message of the
        # server comes only after the page has sent its own, which is a
        # protocol buffer; an open, held and closed stream is the session.
        async with self.target.websocket(STREAMLIT, "/_stcore/stream",
                                         subprotocols=["streamlit"]) as connection:
            await asyncio.sleep(1.0)
            await connection.ping()

    async def sessions(self, name, one, every):
        kind = f"websocket {name}"
        while self.left() > 0:
            excused = self.excused()
            try:
                await asyncio.wait_for(one(), timeout=90)
                self.counts.ok(kind)
            except Exception as error:
                self.counts.fail(kind, error, excused or self.excused())
            await self.pause(every)

    # --- the things that take turns ----------------------------------------

    async def periodically(self, kind, every, first, action):
        await self.pause(first)
        while self.left() > 0:
            async with self.turn:
                if self.left() <= 0:
                    return
                try:
                    await asyncio.to_thread(action)
                    self.counts.ok(kind)
                except Exception as error:
                    self.counts.fail(kind, error, False)
            await self.pause(every)

    def redeploy(self):
        self.round += 1
        space = (API, SHINY, STREAMLIT)[self.round % 3]
        source = self.target.projects / space / SOURCE[space]
        # One changed line, replaced each time: the file does not grow.
        kept = [line for line in source.read_text().splitlines()
                if not line.startswith("# soak round ")]
        source.write_text("\n".join(kept + [f"# soak round {self.round}"]) + "\n")
        self.target.deploy(space)
        self.target.wait_serving(space)

    def change_settings(self):
        self.greeting = f"soak-{int(time.time())}"
        self.target.cli("settings", "set", "--space", API,
                        f"launch.env.GREETING={self.greeting}")
        deadline = time.monotonic() + 180
        while True:
            status, body = self.target.space_get(API)
            if status == 200 and json.loads(body)["greeting"] == self.greeting:
                return
            if time.monotonic() > deadline:
                raise RuntimeError(f"the new setting is not served: {status} {body[:200]!r}")
            time.sleep(0.5)

    def cold_start(self):
        status, body = self.target.space_get(COLD)
        if status != 200:
            raise RuntimeError(f"the idle space answered {status} {body[:200]!r}")
        deadline = time.monotonic() + COLD_IDLE_S + 90
        while self.target.instances(COLD):
            if time.monotonic() > deadline:
                raise RuntimeError("the idle space did not scale to zero")
            time.sleep(0.5)
        began = time.monotonic()
        status, body = self.target.space_get(COLD)
        if status != 200:
            raise RuntimeError(f"the cold start answered {status} {body[:200]!r}")
        self.cold_seconds.append(round(time.monotonic() - began, 2))

    def restart_hub(self):
        before = {space: sorted(i["id"] for i in self.target.instances(space)
                                if i["state"] == "ready")
                  for space in (API, SHINY, STREAMLIT)}
        self.restarting = True
        try:
            subprocess.run(self.target.restart_command, check=True, timeout=180)
            deadline = time.monotonic() + 120
            while True:
                try:
                    if self.target.request(f"localhost:{self.target.port}", "/api/v1/meta",
                                           timeout=5)[0] == 200:
                        break
                except OSError:
                    pass
                if time.monotonic() > deadline:
                    raise RuntimeError("the Hub does not answer 120 s after the restart")
                time.sleep(0.2)
            for space in (API, SHINY, STREAMLIT):
                self.target.wait_serving(space)
        finally:
            self.restarting = False
            self.excused_until = time.monotonic() + 5
        if self.target.backend == "systemd":
            # Instances are units of their own: the same ones must serve.
            for space, ids in before.items():
                after = {i["id"] for i in self.target.instances(space)}
                lost = [i for i in ids if i not in after]
                if lost:
                    raise RuntimeError(f"{space}: instances {lost} did not outlive the restart")

    async def restarts(self):
        for at in self.restart_at:
            await self.pause(self.began + at - time.monotonic())
            if self.left() <= 0:
                return
            async with self.turn:
                log("restarting the Hub")
                try:
                    await asyncio.to_thread(self.restart_hub)
                    self.counts.ok("restart")
                    self.restart_times.append(round(time.monotonic() - self.began))
                except Exception as error:
                    self.counts.fail("restart", error, False)

    async def progress(self):
        while self.left() > 0:
            await self.pause(300)
            self.write()
            log(f"{(time.monotonic() - self.began) / 60:.0f} min: done {self.counts.done}, "
                f"failed {self.counts.failed}")

    def write(self):
        result = self.counts.as_json()
        result.update({
            "seconds": self.seconds,
            "ran_seconds": round(time.monotonic() - self.began),
            "restarts_at_s": self.restart_times,
            "cold_start_seconds": self.cold_seconds,
            "every_s": {"redeploy": self.redeploy_every, "settings": self.settings_every,
                        "cold": self.cold_every},
        })
        Path(self.out).write_text(json.dumps(result, indent=2) + "\n")

    async def run(self):
        self.cold_seconds = []
        self.restart_times = []

        def is_api(body):
            return json.loads(body)["fixture"] == "fastapi"

        tasks = [
            self.requests(API, "/", 0.25 / self.speed, is_api),
            self.requests(SHINY, "/", 5.0 / self.speed, lambda body: b"shiny" in body.lower()),
            self.requests(STREAMLIT, "/_stcore/health", 2.0 / self.speed,
                          lambda body: body.strip() == b"ok"),
            self.sessions("shiny", self.shiny_session, 5.0 / self.speed),
            self.sessions("streamlit", self.streamlit_session, 10.0 / self.speed),
            self.periodically("redeploy", self.redeploy_every, self.redeploy_every / 2,
                              self.redeploy),
            self.periodically("settings", self.settings_every, self.settings_every / 3,
                              self.change_settings),
            self.periodically("cold", self.cold_every, 20.0, self.cold_start),
            self.restarts(),
            self.progress(),
        ]
        try:
            await asyncio.gather(*tasks)
        finally:
            self.write()


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--target", required=True)
    parser.add_argument("action", choices=("deploy", "run", "delete"))
    parser.add_argument("--seconds", type=float, default=24 * 3600.0)
    parser.add_argument("--out", default="load.json")
    parser.add_argument("--speed", type=float, default=1.0,
                        help="do everything this many times as often; for finding in "
                             "minutes a leak that the light load shows in hours")
    parser.add_argument("--no-restarts", action="store_true",
                        help="never restart the Hub: one process for the whole run")
    args = parser.parse_args()
    target = Target(args.target)
    if args.action == "deploy":
        for space in SPACES:
            log(f"deploying {space}")
            target.deploy(space)
            target.wait_serving(space)
    elif args.action == "delete":
        for space in SPACES:
            target.cli("delete", "--yes", "--space", space)
    else:
        load = Load(target, args.seconds, args.out, args.speed, not args.no_restarts)
        asyncio.run(load.run())
        log(f"done {load.counts.done}, failed {load.counts.failed}, "
            f"while restarting {load.counts.during_restart}")


if __name__ == "__main__":
    main()
