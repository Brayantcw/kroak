"""Runs a terminal UI in a 180x50 terminal and measures it on a cluster filled by load.py.

    kubectl proxy --port=18001 &
    python3 bench/measure.py kroak -A
    python3 bench/measure.py k9s -A -c pods
"""
import fcntl, http.client, json, os, pty, select, statistics, struct, subprocess, sys, termios, threading, time

pid, fd = pty.fork()
if pid == 0:
    time.sleep(0.2)
    os.environ.update(TERM="xterm-256color")
    os.execvp(sys.argv[1], sys.argv[1:])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 180, 0, 0))


def drain(seconds):
    end = time.time() + seconds
    while (left := end - time.time()) > 0:
        if select.select([fd], [], [], left)[0]:
            os.read(fd, 1 << 16)


def usage():
    rss, cpu = subprocess.check_output(["ps", "-o", "rss=,time=", "-p", str(pid)], text=True).split()
    parts = [float(p) for p in cpu.split(":")]
    return int(rss) / 1024, sum(p * 60**i for i, p in enumerate(reversed(parts)))


def phase(name, seconds):
    _, before = usage()
    start = time.time()
    drain(seconds)
    rss, after = usage()
    print(f"{name:<8} memory {rss:6.0f} MB   cpu {100 * (after - before) / (time.time() - start):5.1f}%")


def keys(name):
    times = []
    for n in range(60):
        drain(0.037)
        start = time.perf_counter()
        os.write(fd, b"jk"[n % 2 : n % 2 + 1])
        seen = b""
        # The cursor row is drawn in reverse video, so wait for that and not for any output.
        while not any(s in seen for s in (b"\x1b[7m", b";7m", b"[1;7")) and time.perf_counter() - start < 1:
            if select.select([fd], [], [], 0.5)[0]:
                seen += os.read(fd, 1 << 16)
        times.append((time.perf_counter() - start) * 1000)
        if times[-1] >= 500:
            return print(f"{name:<8} key response: not measurable, no reversed cursor seen")
    times.sort()
    print(f"{name:<8} key response: median {statistics.median(times):.1f} ms, worst {times[-1]:.1f} ms")


stop, counts = False, [0] * 8


def churn(worker):
    conn, i = http.client.HTTPConnection("127.0.0.1", 18001, timeout=20), worker
    while not stop:
        p, i = i % 10_000, i + 8
        path = f"/api/v1/namespaces/team-{p % 20:02}/pods/app-{p % 200:03}-{p:05}"
        body = json.dumps({"metadata": {"labels": {"n": str(i)}}})
        conn.request("PATCH", path, body, {"Content-Type": "application/merge-patch+json"})
        conn.getresponse().read()
        counts[worker] += 1


drain(12)
phase("idle", 10)
threads = [threading.Thread(target=churn, args=(w,)) for w in range(8)]
start = time.time()
for t in threads:
    t.start()
phase("changing", 12)
keys("changing")
stop = True
for t in threads:
    t.join()
print(f"{sum(counts) / (time.time() - start):.0f} pod updates per second")
os.write(fd, b"\x03")
drain(0.5)
