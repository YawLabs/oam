# Design: Windows timer resolution, and why oam does not raise it

Status: **DECLINED -- not implemented, and not planned.** Recorded 2026-12-02 in
answer to #507, which proposed raising the process timer resolution as an
alternative to the yield-based wait #506 shipped. The decision is the same one
#507 argues for, now with the measurements that settle its two open questions.
Scope: the Windows OS timer tick, how it shows up in oam, and what a scoped
high-resolution wait would and would not buy. Windows only; nothing here
changes the other platforms.

## The problem #507 came from

On Windows the OS timer tick is about 10-16 ms, and a `Sleep`/park for any
duration below one tick takes a whole tick. #506 was that tick showing up on a
hot path: the HTTP connection pool's freshness gate
(`crates/oam_core/src/http_client/pool.rs`) waited out a 1 ms window with
`tokio::time::sleep`, so every back-to-back fetch on one pooled connection cost
a tick -- measured at 10.1 ms per request. The fix shipped as f6f6b1a1 (#510):
wait the window out with `tokio::task::yield_now` instead of a timer, so the
wait lasts the window and not the tick. That took the same measurement to
1.3-1.4 ms per request.

#507 is the other route, filed so the trade-off was on file: call
`timeBeginPeriod(1)` (or `NtSetTimerResolution`) at startup, shrink the tick,
and let every short timer in oam fire near its deadline -- the gate's sleep,
`setTimeout(fn, 1)`, and tokio timers in general. #507 named two things to
settle before revisiting: whether another per-operation timer wait turns up on
a hot path, and what a scoped form would actually cost and buy.

## What the tick actually is on this host

Measured 2026-12-02 on win32-arm64 (12 logical cores, Windows 10.0.26300),
node v26.14.0, oam 0.23.0 (release, `target/release/oam.exe`, built at
739ecd68 -- the release commit; the three commits after it in the tree at the
time of measuring touch only the unix event-loop path, the release scripts and
the changelog, none of which is in this binary's behavior). A plain
`Thread.Sleep(1)` in a C# harness, interleaved A/B against the two candidate
fixes, 150 samples each, three rounds:

| wait, 1 ms | min | p50 | mean | p90 | max |
|---|---|---|---|---|---|
| `Thread.Sleep(1)`, default resolution | 1.16 | 4.3-8.8 | 5.3-9.4 | 10.4-15.5 | 16.6 |
| `Thread.Sleep(1)`, `timeBeginPeriod(1)` | 1.01 | 1.3-2.0 | 1.4-1.7 | 2.0-2.1 | 2.5 |
| `CreateWaitableTimerExW(HIGH_RESOLUTION)` | 1.01 | 1.3-1.4 | 1.3-1.4 | 1.5-1.6 | 1.9 |
| a plain waitable timer, no `HIGH_RESOLUTION` | 1.01 | 10.0 | 9.9 | 15.8 | 22.5 |

So the tick is real (p50 ~10 ms for a 1 ms wait, confirmed by the plain timer),
and both fixes #507 names work: `timeBeginPeriod(1)` and a high-resolution
waitable timer each land a 1 ms wait at 1.3-2.0 ms. The high-resolution timer
is the more precise of the two and needs no process-wide setting.

Note for anyone re-measuring: an early run of this harness reported
`timeBeginPeriod(1)` making the wait *worse* (p50 22.9 ms). That was a
background `node` HTTP server holding a core, not the API -- the interleaved
run above, with the machine otherwise idle, is the real result. Pin the box
before believing a number here.

## Why oam still does not do it

### 1. There is no hot path left for it to fix

#507's own trigger for revisiting is "if another per-operation timer wait turns
up on a hot path". An audit of every timed wait in `crates/*/src` (production
code, `#[cfg(test)]` and `tests/` excluded) found **none**: every remaining
short `sleep`/`timeout` is on an error path (a refused accept, a named-pipe
dial that failed for a reason other than timeout, a non-blocking stdout), a
rare path (server close, `spawnSync` reaping, process teardown), a startup path
(`vm` watchdog, `--process-timeout`), or a per-connection bound whose wait ends
when the operation completes (a TLS handshake timeout, `connectTimeout`,
`headersTimeout` -- all at undici's >= 998 ms floor, or node's own second-scale
defaults).

The two near-misses, and why they are not the case #507 describes:

- `crates/oam_core/src/http_server.rs:3663` -- the h2c preface probe sleeps
  5 ms doubling to 250 ms, and only while the bytes so far are a *prefix* of
  the 24-byte preface. An ordinary HTTP/1.1 request returns at the first
  non-matching peek. A client that trickles the preface one byte at a time
  pays a tick per byte; nothing in a normal run does.
- `crates/oam_engine/src/node_ops.rs:2061` -- a `1 ms -> 50 ms` backoff on a
  `WouldBlock` stdout write. It needs stdout to be non-blocking, which nothing
  in oam sets; on Windows only a concurrently closed pipe produces it.

`setTimeout(fn, 1)` is a timer surface, not a hidden gate, and it already
matches node (below).

### 2. Raising the resolution would diverge from node, not converge

libuv never raises the timer resolution, so node's short timers pay the tick
too. Measured on the same host:

| | node v26.14.0 | oam 0.23.0 |
|---|---|---|
| `setTimeout(fn, 1)` duration, p50 over 40 | 8.2-8.9 ms | 8.3-10.7 ms |

oam is already at parity. Shrinking oam's tick would make `setTimeout(fn, 1)`
fire at ~1 ms where node takes ~9 ms -- a new divergence, in the opposite
direction, on the most commonly used timer in JavaScript. The conformance
cases that pin timer-vs-immediate ordering (470, 690) would need re-measuring
on Windows, and any case that pins a short-timer duration would have to be
told about a second, non-node timing regime.

### 3. The gate cannot use a sub-tick wait anyway

This is the part that decides it. The gate's window is **1 ms**, and a
high-resolution waitable timer on this host has a p50 of 1.3-1.4 ms for a 1 ms
request -- it cannot deliver a sub-millisecond wait, because the scheduler
still has to run the waiting thread. So even with `timeBeginPeriod` or a
high-resolution timer in place, waiting out the gate's 1 ms window on a timer
would cost about as much wall time as the 1.3-1.4 ms the yield loop already
achieves -- while adding a thread wake and, for `timeBeginPeriod`, a
process-wide power cost.

The yield loop's real advantage is not that it is precise. It is that it keeps
driving the I/O driver: `yield_now` defers the task (tokio's
`context::defer`), and a worker with nothing else to run polls the driver with
a zero timeout (`park_yield`) before it wakes deferred tasks. That is what lets
the connection's own dispatcher read an in-flight FIN during the wait, which is
the whole point of the gate (#155). A timer wait parks the task and does not.

### What the yield loop costs, measured

The trade is real and worth recording, since it is the price of not raising the
tick. 400 back-to-back fetches on one pooled connection, best-of-5 batches,
median reported, one process per row, warmup before each; the `burn` row burns
a measured 2 ms of CPU between requests (no timer) so the entry ages past the
1 ms window and the gate does *not* fire, and its burn cost is subtracted back
out -- so both rows are fetch-only:

| client | gate fires (reuse) | gate skipped (aged past) |
|---|---|---|
| node v26.14.0 | 244 us wall / 353 us CPU | 944 us wall / 1135 us CPU |
| oam 0.23.0 | 1289 us wall / 1602 us CPU | 975 us wall / 781 us CPU |

Reproduced across three rounds. oam's reuse path is ~0.3-0.5 ms of extra wall
and ~0.6-0.8 ms of extra CPU per request over its own fresh-connect path, which
is the yield loop keeping a worker busy (and polling the driver) for the rest
of the window. A scoped high-resolution timer cannot remove that: the window
has to be waited out either way, and the sub-tick precision it buys is not
available below ~1.3 ms. What would remove it is removing the gate, and #510's
own measurement (a 400-origin sweep with `FRESH_GATE` at 0, plus #155's three
e2e tests passing three times) says the gate can no longer be shown to matter
on loopback -- but a slower link or a busier host widens the race it covers, so
it stays. That is a separate question from #507 and is not settled here.

## What a scoped form would be, if one is ever needed

If a genuine sub-tick wait turns up on a hot path later, prefer the scoped form
#507 itself recommends, in this order:

1. **`CreateWaitableTimerExW` with `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`**
   (`0x2`), `SetWaitableTimerEx` on a negative (relative) 100 ns due time,
   `WaitForSingleObject`. It needs no process-wide setting, and it is
   reachable today: `windows-sys` 0.61 is already a dependency of `oam_core`
   with `Win32_System_Threading` and `Win32_Security` enabled
   (`crates/oam_core/Cargo.toml`), and `Win32_System_Threading` already
   declares all of these. Use it for a specific wait, on the thread that has to
   block.
2. **`timeBeginPeriod(1)` / `timeEndPeriod(1)` bracketing a wait**, not at
   startup. This needs the `Win32_Media` feature added to the `windows-sys`
   dependency; the declaration lives in `Win32/Media/mod.rs` and is gated on
   it. Per-process since Windows 10 2004, so it no longer costs the whole
   machine, but the cost is still paid by the process doing the waiting.

What is not acceptable is #507's original shape -- `timeBeginPeriod(1)` at
startup, for the process's whole life. It would diverge from node's timer
behaviour (section 2), keep the CPU out of deep idle states for a long-lived,
mostly idle MCP sidecar, and buy nothing that is currently measurable.

## Verification

- The tick, `timeBeginPeriod(1)` and the high-resolution waitable timer
  numbers are from a C# harness (`Thread.Sleep(1)`, interleaved A/B, 150
  samples x 3 rounds), run on an idle box as described above. They are a
  host-specific measurement, not a portable constant.
- The audit of timed waits is a read of `crates/*/src` with the test modules
  and `tests/` excluded; the two near-misses are cited by line so they can be
  re-checked as the code moves.
- The gate A/B is the fetch benchmark above, one process per row.
- `setTimeout(fn, 1)` parity is 40 samples per runtime, repeated across runs.
- No code changed: this doc records a decision. `crates/oam_core/src/http_client/pool.rs`
  carries the same conclusion next to `FRESH_GATE` and `yield_until`, where the
  next reader of that code will meet it.

Related: #506 (the gate's tick, fixed), #510 (the fix), #155 (the gate's
reason to exist), #301 (the gate itself), #507 (this decision).

Amended 2026-12-18: `FRESH_GATE` is now 250 us, not 1 ms (re-swept on Windows
arm64; see the constant in `crates/oam_core/src/http_client/pool.rs`). The
analysis above is unchanged -- the 1 ms figures are the decision's own
measurements -- but "the gate stays" no longer means "the gate stays at 1 ms".
