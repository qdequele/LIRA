#!/usr/bin/env python3
"""Compare two local release binaries with synthetic data (Python 3.9+).

python3 workloads/benchmark_incremental.py ./main ./candidate > samples.jsonl

Each pair uses two fresh processes and alternates their order. Output contains
one JSON record per workload per process. Compare medians of the per-run stats.
On Unix, load_1m records the one-minute load at process start and at reporting.
Use --mode mixed to measure search and updates together on the same index.
Use --mixed-shape plain, facets, filter or varied to isolate repeated range
and facet work. --mixed-seconds controls the length of the timed interval.
Set --mixed-queries above the number of reads between writes to vary the terms.
Use --mixed-change-facet to change numeric postings with every title edit.
Use --mode search --per-core 1 --multi 16 to exercise the queue on a 12-core host.
"""
import argparse
import hashlib
import http.client
import json
import math
import os
import random
import socket
import statistics
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path

clock = time.perf_counter


def request(client, path, body=None, method=None):
    if isinstance(body, bytes):
        mime = "application/x-ndjson"
    else:
        mime = "application/json"
        if body is not None:
            body = json.dumps(body)
    client.request(method or ("GET" if body is None else "POST"), path, body, {"Content-Type": mime})
    response = client.getresponse()
    result = json.loads(response.read())
    if not 200 <= response.status < 300:
        raise RuntimeError(result)
    return result


@contextmanager
def server(binary, args):
    with tempfile.TemporaryDirectory() as directory:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        flags = ["--experimental-ordered-index-writes"] if args.ordered else []
        env = {k: v for k, v in os.environ.items() if not k.startswith("MEILI_")}
        process = subprocess.Popen(
            [str(binary.resolve()), "--no-analytics", "--http-addr", f"127.0.0.1:{port}",
             "--max-indexing-threads", "4", "--experimental-nb-searches-per-core",
             str(args.per_core), "--log-level", "WARN", *flags],
            cwd=directory, env=env, stdout=subprocess.DEVNULL,
        )
        client = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        try:
            for _ in range(300):
                if process.poll() is not None:
                    raise RuntimeError("Server exited during startup")
                try:
                    request(client, "/health")
                    break
                except ConnectionRefusedError:
                    client.close()
                    time.sleep(.05)
            else:
                raise TimeoutError("Server startup")
            yield client
        finally:
            client.close()
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def wait(client, uid):
    start = clock()
    while clock() - start < 300:
        task = request(client, f"/tasks/{uid}")
        if task["status"] == "succeeded":
            return task
        if task["status"] not in ("enqueued", "processing"):
            raise RuntimeError(task)
        time.sleep(.002)
    raise TimeoutError(uid)


def stats(samples):
    ordered = sorted(samples)
    return dict(p50=statistics.median(samples), p95=ordered[math.ceil(.95 * len(samples)) - 1],
                p99=ordered[math.ceil(.99 * len(samples)) - 1])


def word(i):
    x = (i * 15485863) % (26 ** 6)
    return "".join(chr(97 + (x // 26**k) % 26) for k in range(6))


def seed(client, name, rows):
    url = f"/indexes/{name}"
    settings = {"searchableAttributes": ["title"], "filterableAttributes": ["tag", "group"]}
    wait(client, request(client, url + "/settings", settings, "PATCH")["taskUid"])
    data = b"".join(json.dumps(row).encode() + b"\n" for row in rows)
    start = clock()
    wait(client, request(client, url + "/documents?primaryKey=id", data)["taskUid"])
    elapsed = (clock() - start) * 1000
    count = request(client, url + "/stats")["numberOfDocuments"]
    if count != data.count(b"\n"):
        raise RuntimeError(f"Incorrect document count {count}")
    return elapsed


def replace(client, name, document):
    url = f"/indexes/{name}"
    start = clock()
    uid = request(client, url + "/documents", [document])["taskUid"]
    ack = clock()
    # The revision check prevents the previous version from passing the probe.
    while clock() - start < 60:
        hits = request(client, url + "/search", {"q": document["title"], "limit": 4})["hits"]
        if document in hits:
            break
        time.sleep(.002)
    else:
        raise TimeoutError(uid)
    visible = clock()
    task = wait(client, uid)
    done = clock()
    trace = request(client, f"/batches/{task['batchUid']}")["stats"]["progressTrace"]
    # Server task duration and trace exclude client-side polling. Keep the
    # post-processing subset separately so both fast paths can be checked.
    return dict(ack_ms=(ack-start)*1000, hit_ms=(visible-start)*1000, done_ms=(done-start)*1000,
                task_duration=task["duration"], trace=trace,
                steps={k: v for k, v in trace.items() if k.endswith((" > word fst", " > facet search"))})


def updates(client, args, name, cardinality, emit):
    stable = dict(id=0, title="orchard", tag="north", group="gold")
    changing = dict(id=1, title="wintertime", tag="lavender", group="fixed")
    anchor = dict(id=2, title="orchard lighthouse", tag=["north", "south"], group="fixed")
    spelling = dict(id=3, title="orchard", tag="café", group="fixed")

    def rows():
        yield from [stable, changing, anchor, spelling]
        for i in range(args.rows):
            value = word(i % cardinality)
            yield dict(id=i+4, title=value, tag=value, group="other")

    emit(f"{name}/import", done_ms=seed(client, name, rows()))
    cases = ["title"] if name == "low" else [
        "title", "metadata", "facet_count", "small_facet", "large_facet", "spelling_facet",
        "new_word"]
    results = {case: [] for case in cases}
    rng = random.Random(37)
    for r in range(args.rounds + 1):
        rng.shuffle(cases)
        for i, case in enumerate(cases):
            doc = changing if case in ("large_facet", "new_word") else stable
            if case == "title":
                doc["title"] = ("lighthouse", "orchard")[r % 2]
            elif case == "facet_count":
                doc["tag"] = ("south", "north")[r % 2]
            elif case == "small_facet":
                doc["group"] = ("gray", "gold")[r % 2]
            elif case == "large_facet":
                doc["tag"] = ("turquoise", "lavender")[r % 2]
            elif case == "spelling_facet":
                # The two values share one normalized facet-search key.
                doc = spelling
                doc["tag"] = ("cafe", "café")[r % 2]
            elif case == "new_word":
                doc["title"] = ("summertime", "wintertime")[r % 2]
            doc["revision"] = r * len(cases) + i
            sample = replace(client, name, doc)
            if "facet" in case:
                field = "group" if case == "small_facet" else "tag"
                hits = request(client, f"/indexes/{name}/facet-search",
                               {"facetName": field, "facetQuery": doc[field]})["facetHits"]
                expected = 2 if case == "facet_count" else 1
                if {"value": doc[field], "count": expected} not in hits:
                    raise RuntimeError((case, doc, hits))
            if r:  # discard the first update of each type
                results[case].append(sample)
    for case, samples in results.items():
        emit(f"{name}/{case}", hit_ms=stats([s["hit_ms"] for s in samples]),
             done_ms=stats([s["done_ms"] for s in samples]), samples=samples)


def fingerprint(results):
    return hashlib.sha256(json.dumps(results, sort_keys=True).encode()).hexdigest()


def mixed_queries(args):
    queries = []
    for i in range(args.mixed_queries):
        q = word(i*7)[:(6, 2, 1, 6)[i % 4]]
        query = dict(q=q, limit=10, attributesToRetrieve=["id"], showRankingScore=True)
        if args.mixed_shape in ("plain", "facets"):
            # Avoid matching either version of the updated probe by prefix.
            if q[0] in "ol":
                query["q"] = "p" + q[1:]
        else:
            minimum = i % 23 if args.mixed_shape == "varied" else 0
            query["filter"] = f"group >= {minimum}"
        if args.mixed_shape in ("full", "varied", "facets"):
            query["facets"] = ["group"] if i % 3 == 0 else []
        queries.append(query)
    return queries


def mixed(client, args, emit):
    """Four reader connections and five scheduled replacements/s."""
    def rows():
        yield dict(id=0, title="orchard", tag="probe", group=-1)
        yield dict(id=1, title="orchard lighthouse", tag="seed", group=-1)
        for i in range(args.rows):
            value = word(i)
            yield dict(id=i+2, title=value, tag=value, group=i % 50)

    seed(client, "live", rows())
    queries = mixed_queries(args)

    def search(connection, i):
        result = request(connection, "/indexes/live/search", queries[i])
        return [result["hits"], result["estimatedTotalHits"], result.get("facetDistribution")]

    def at(due):
        delay = due - clock()
        if delay > 0:
            time.sleep(delay)

    def reader(worker):
        connection = http.client.HTTPConnection(client.host, client.port, timeout=60)
        try:
            search(connection, worker % len(queries))
            samples = []
            for n in range(worker, args.read_rate * args.mixed_seconds, 4):
                due = start + n/args.read_rate
                at(due)
                before = clock()
                query = n % len(queries)
                result = search(connection, query)
                end = clock()
                if result != expected[query]:
                    raise RuntimeError(f"Search results changed for query {query}")
                # Retain scheduling delay as a separate measurement under load.
                samples.append([(end-before)*1000, (end-due)*1000])
            return samples
        finally:
            connection.close()

    expected = [search(client, i) for i in range(len(queries))]
    doc = dict(id=0, title="lighthouse", tag="probe", group=-1, revision=-1)
    replace(client, "live", doc)
    start = clock() + .15
    with ThreadPoolExecutor(max_workers=4) as pool:
        futures = [pool.submit(reader, i) for i in range(4)]
        writes = []
        for i in range(5 * args.mixed_seconds):
            due = start + .02 + i/5
            at(due)
            late_ms = (clock()-due)*1000
            doc.update(title=("orchard", "lighthouse")[i % 2], revision=i)
            if args.mixed_change_facet:
                # Both values stay below the readers' range. A stale posting
                # must not accidentally expose a control document.
                doc["group"] = (-2, -1)[i % 2]
            writes.append(dict(late_ms=late_ms, **replace(client, "live", doc)))
        reads = [sample for future in futures for sample in future.result()]
    digest = fingerprint(expected)
    emit("mixed", shape=args.mixed_shape, change_facet=args.mixed_change_facet,
         rate=args.read_rate, seconds=args.mixed_seconds, queries=len(queries),
         hit_ms=stats([s["hit_ms"] for s in writes]),
         done_ms=stats([s["done_ms"] for s in writes]), search_ms=stats([s[0] for s in reads]),
         scheduled_ms=stats([s[1] for s in reads]), digest=digest, writes=writes, reads=reads)
    return digest


def searches(client, args, emit):
    rng = random.Random(23)
    vocabulary = [word(i) for i in range(512)]
    titles = [" ".join(rng.choices(vocabulary, k=32)) for _ in range(args.search_rows)]
    seed(client, "hot", (dict(id=i, title=t, group=i % 50) for i, t in enumerate(titles)))
    queries = []
    for i, title in enumerate(titles[:48]):
        words = title.split()
        q = [" ".join(words[:4]), " ".join(words[:3]), words[0][:2],
             '"' + " ".join(words[:2]) + '"'][i % 4]
        queries.append(dict(q=q, limit=10, attributesToRetrieve=["id"], showRankingScore=True,
                            facets=["group"] if i % 3 == 0 else []))

    def search(connection, i):
        if args.multi > 1:
            # One permit covers the entire request. Keep responses small enough
            # that decoding the JSON does not dominate server-side work.
            batch = [dict(queries[(i+j) % len(queries)], indexUid="hot", limit=1, facets=[])
                     for j in range(args.multi)]
            response = request(connection, "/multi-search", {"queries": batch})
            return [(r["hits"], r["estimatedTotalHits"]) for r in response["results"]]
        result = request(connection, "/indexes/hot/search", queries[i])
        return (result["hits"], result["estimatedTotalHits"], result.get("facetDistribution"))

    expected = [search(client, i) for i in range(len(queries))]
    digest = fingerprint(expected)
    for clients in dict.fromkeys((1, args.clients)):
        barrier = threading.Barrier(clients, timeout=60)

        def run(worker):
            connection = http.client.HTTPConnection(client.host, client.port, timeout=60)
            try:
                search(connection, worker % len(queries))
                barrier.wait()
                samples = []
                started = clock()
                for j in range(len(queries) * args.cycles):
                    i = (j + 7 * worker) % len(queries)
                    before = clock()
                    result = search(connection, i)
                    samples.append((clock() - before) * 1000)
                    if result != expected[i]:
                        raise RuntimeError(f"Search results changed for query {i}")
                return started, clock(), samples
            finally:
                connection.close()

        with ThreadPoolExecutor(max_workers=clients) as pool:
            runs = list(pool.map(run, range(clients)))
        elapsed = max(r[1] for r in runs) - min(r[0] for r in runs)
        samples = [t for _, _, times in runs for t in times]
        emit(f"search/{clients}", digest=digest, qps=len(samples) / elapsed,
             latency_ms=stats(samples), samples=samples)
    return digest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--pairs", type=int, default=4)
    parser.add_argument("--rounds", type=int, default=12)
    parser.add_argument("--rows", type=int, default=400000)
    parser.add_argument("--search-rows", type=int, default=80000)
    parser.add_argument("--clients", type=int, default=24)
    parser.add_argument("--multi", type=int, default=1, help="Group N queries in one multi-search")
    parser.add_argument("--per-core", type=int, default=4)
    parser.add_argument("--read-rate", type=int, default=800, help="Scheduled reads/s in mixed mode")
    parser.add_argument("--mixed-seconds", type=int, default=4, help="Timed duration in mixed mode")
    parser.add_argument("--mixed-queries", type=int, default=64,
                        help="Number of queries in the repeating mixed workload")
    parser.add_argument("--mixed-change-facet", action="store_true",
                        help="Also change the updated document's numeric group")
    parser.add_argument("--mixed-shape", default="full",
                        choices=["full", "plain", "filter", "facets", "varied"],
                        help="Query mix during writes (default: full range plus occasional facets)")
    parser.add_argument("--cycles", type=int, default=3, help="48 searches per client per cycle")
    parser.add_argument("--mode", choices=["all", "search", "updates", "mixed"], default="all")
    parser.add_argument("--ordered", action="store_true", help="Use ordered index writes on both sides")
    args = parser.parse_args()
    if min(args.pairs, args.rounds, args.rows, args.clients, args.per_core,
           args.cycles, args.multi, args.read_rate, args.mixed_seconds, args.mixed_queries) < 1:
        parser.error("All counts must be positive")
    if args.search_rows < 48:
        parser.error("Search requires at least 48 documents")
    sides = [("main", args.baseline), ("branch", args.candidate)]
    expected = {}

    def load():
        return round(os.getloadavg()[0], 2) if hasattr(os, "getloadavg") else None

    for pair in range(1, args.pairs + 1):
        for label, binary in sides:
            initial_load = load()

            def emit(case, **results):
                print(json.dumps(dict(pair=pair, label=label, case=case,
                                      load_1m=[initial_load, load()], **results)), flush=True)

            with server(binary, args) as client:
                if args.mode in ("all", "updates"):
                    updates(client, args, "low", 64, emit)
                    updates(client, args, "high", args.rows, emit)
                for mode, benchmark in [("search", searches), ("mixed", mixed)]:
                    if args.mode in ("all", mode):
                        digest = benchmark(client, args, emit)
                        if digest != expected.setdefault(mode, digest):
                            raise RuntimeError(f"{mode} results differ between processes")
        sides.reverse()


if __name__ == "__main__":
    main()
