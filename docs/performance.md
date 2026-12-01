# Performance, as measured

The specification sets performance targets for stage 1 and asks that each
be measured and recorded (target T-4). They are targets, not gates. This
page records one measurement.

**Read the numbers with these limits in mind.**

*   The machine is not the reference host. It is a small virtual machine
    that other work was using at the same time: the load average was 1.2
    when the run began and 9.3 when it ended, the load generators ran on
    the same four cores as the Hub and the applications.
*   Only the testing-only `process` backend was measured. Nothing here
    says what the `systemd` backend costs.
*   Plain HTTP on the loopback address. No TLS.
*   Each figure is from one run.

## The machine and the method

| | |
| --- | --- |
| Date | 2026-12-01 |
| Processor | Intel Xeon, 2.30 GHz, 4 cores (virtual) |
| Memory | 15.7 GiB |
| System | Ubuntu 24.04.5, Linux 6.18 |
| Hub | `openseat-hub 0.1.0`, release build, `process` backend |
| Tools | oha 1.17.0, Python 3.13.18, uv 0.11.32, the `websockets` package |

Everything is done by one script:

```bash
cargo build --release -p openseat-hub -p openseat-cli
uv run --with websockets tests/perf/perf.py --out results.json
```

It starts a Hub in a scratch directory, signs in with the real client,
deploys the fixtures, measures, and removes everything. The fixtures are
the FastAPI and Shiny for Python fixtures of the end-to-end tests, and the
scale fixture in `tests/perf/fixtures/scale/`: an ASGI application without
a framework, run by uvicorn, that answers HTTP with a short text and echoes
WebSocket messages. Requests through the proxy carry a Hub token. "Direct"
means a request to the instance's own Unix socket, round the Hub.

The raw output of the run is `tests/perf/results/2026-12-01.json`.

## The targets

| Target of the specification | Value | Measured | Met here |
| --- | --- | --- | --- |
| Proxy overhead per request, excluding waiting for a slot | under 1 ms median, under 5 ms at the 99th percentile | 0.36 to 0.37 ms median, 1.1 to 1.2 ms at the 99th percentile | yes |
| Concurrent WebSocket connections on one node | 5,000 | 5,000 opened through the proxy in 5.1 s, none failed, all answered | yes |
| Instances on one node | 200 | 200 instances of the scale fixture, ready 10.3 s after the first deployment began | yes, with the scale fixture |
| A timer fires after its configured value | within 1 second | an idle instance was gone 0.01 to 0.05 s after its `idle_timeout` of 5 s, in 10 rounds | yes |
| The Hub routes again after a restart with 200 instances to adopt | within 5 seconds | 0.45 s after the process was started | yes |
| A deployment that reuses an environment reaches `activating` | within 10 seconds, plus the application's start-up time | the whole `openseat deploy`, start included, took 0.53 to 0.70 s | yes |
| First log line shown by `openseat deploy` after the upload | within 2 seconds | not measured by itself; the whole deployment took under 0.7 s, and its first output came after 0.01 s | yes, by the bound |
| Memory of the Hub process with 200 instances and 5,000 WebSockets | under 300 MiB | 185 MiB resident | yes |

## Request overhead

FastAPI fixture, one instance. oha sent requests at a fixed rate for 20
seconds, with latency correction. The rate is far below what the instance
can do, so the latency is the path's and not a queue's.

| Connections, rate | Path | Median | 90th | 99th |
| --- | --- | --- | --- | --- |
| 1, 100/s | direct, connection kept open | 0.756 ms | 1.083 ms | 1.944 ms |
| 1, 100/s | direct, new connection each time | 0.965 ms | 1.451 ms | 3.948 ms |
| 1, 100/s | through the proxy | 1.126 ms | 1.496 ms | 3.060 ms |
| 8, 400/s | direct, connection kept open | 0.639 ms | 1.012 ms | 3.006 ms |
| 8, 400/s | direct, new connection each time | 0.851 ms | 1.648 ms | 5.106 ms |
| 8, 400/s | through the proxy | 0.997 ms | 1.542 ms | 4.159 ms |

The overhead in the table of targets is the proxy's row minus the first
row. The proxy opens a new connection to the instance for every request;
against the second row, where the direct client does the same, it adds
0.15 to 0.16 ms at the median.

Without a rate limit, with 32 connections: 2,969 requests per second
direct and 2,191 through the proxy, all answered `200`. One uvicorn process
is the limit in both.

## WebSocket messages

Shiny for Python fixture: the client changes an input and waits for the
value the application computes from it. 200 changes on each connection,
direct and proxied in turn, twice.

| Case | Path | Median | 90th | 99th |
| --- | --- | --- | --- | --- |
| One session | direct | 1.117 ms | 1.926 ms | 3.086 ms |
| One session | through the proxy | 0.913 ms | 1.947 ms | 3.324 ms |
| Ten sessions at once | direct | 4.801 ms | 8.706 ms | 19.038 ms |
| Ten sessions at once | through the proxy | 5.166 ms | 7.490 ms | 11.993 ms |

What Shiny needs to compute is larger than what the proxy adds, and the
machine was busy: in two of the four comparisons the proxied path came out
faster, which only says that the difference is below the noise.

The echo of the scale fixture shows the proxy alone. One connection, 2,000
messages each way: 0.120 ms median direct and 0.176 ms through the proxy
(0.307 ms and 0.500 ms at the 99th percentile). The proxy adds about
0.06 ms to a message.

With all 5,000 connections open, an echo on 500 of them took 0.65 ms at
the median and 3.1 ms at the 99th percentile.

## Scale, memory and restart

Four spaces of the scale fixture with 50 instances each. 5,000 WebSockets
through the proxy, 25 on each instance.

| | |
| --- | --- |
| Hub memory before | 59 MiB |
| Hub memory with 200 instances | 60 MiB |
| Hub memory with 200 instances and 5,000 WebSockets | 185 MiB |
| Open file descriptors of the Hub then | 10,233 |
| Instances holding connections | 200 of 200 |

The Hub needs two file descriptors for each WebSocket. The limit on open
files must allow it; the script raises it to 20,000 for the Hub.

The Hub was then killed with `SIGKILL`, with every connection open, and
started again. Times are from the start of the new process.

| | |
| --- | --- |
| The API answers | 0.436 s |
| The first space is routed | 0.439 s |
| All four spaces are routed | 0.449 s |
| Instances adopted | 200 of 200, with the ids they had |
| Instances reached through the proxy afterwards | 200 of 200, in 0.93 s |

## Cold start from zero

A space with `min_instances = 0` and `idle_timeout = "5s"`. After the
instance was gone, one request with a token; the Hub starts an instance
and holds the request until it is ready. Five rounds each.

| Fixture | First request | The same request, warm (median) |
| --- | --- | --- |
| FastAPI | 517, 517, 518, 526, 526 ms | 1.3 ms |
| Scale fixture | 507, 505, 539, 544, 507 ms | 0.9 ms |

**Known limitation.** Both fixtures take just over 500 ms although they
start at different speeds. The Hub asks a starting instance whether it is
ready every 500 ms, the interval the content types set, and the first
question comes before the application listens. A cold start therefore costs
at least one interval. The specification sets no target for it. The number
is recorded as it is; nothing was changed to improve it.

## What was not measured

*   Anything with the `systemd` backend, or on the reference host.
*   The 200 instances were the scale fixture, which needs about as little
    memory as a Python process can. 200 real applications need more
    memory than this machine has.
*   TLS, and a reverse proxy in front of the Hub.
*   Streamlit and the R types.
*   A long run. The specification asks for 24 hours under light load
    before a release, to show that memory does not grow.

## Installation (target T-1)

`tests/e2e/install.sh`, run by the `package` job of CI on a fresh hosted
Ubuntu 24.04 machine, 2026-12-01:

| Step | Time |
| --- | --- |
| Install the package with apt, with its dependencies | 42 s |
| Write `/etc/openseat/hub.toml` | under 1 s |
| Check the host, create the administrator, start the services | 22 s |
| A publisher signs in, deploys a FastAPI application and opens it | 2 s |
| Restart the Hub, back up, delete, remove the package | 10 s |
| In all | 76 s |

The target is an installation in under 30 minutes by a person following
the guide. The script takes the guide's steps without a person's reading
and typing time, and the package was already built.
