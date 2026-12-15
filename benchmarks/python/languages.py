import sys
import time


def fibonacci(n: int) -> int:
    if n < 2:
        return n
    return fibonacci(n - 1) + fibonacci(n - 2)


def loops(u: int) -> int:
    r = 7919
    a = [0] * 10000
    for i in range(10000):
        ai = a[i]
        for j in range(10000):
            ai = ai + (j % u)
        a[i] = ai + r
    return a[r]


def min3(a: int, b: int, c: int) -> int:
    m = a
    if b < m:
        m = b
    if c < m:
        m = c
    return m


def lev(s1: bytes, s2: bytes) -> int:
    if len(s1) <= len(s2):
        str1, str2 = s1, s2
    else:
        str1, str2 = s2, s1
    m, n = len(str1), len(str2)
    prev = list(range(m + 1))
    curr = [0] * (m + 1)
    for i in range(1, n + 1):
        curr[0] = i
        for j in range(1, m + 1):
            cost = 0 if str1[j - 1] == str2[i - 1] else 1
            curr[j] = min3(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost)
        prev, curr = curr, prev
    return prev[m]


def main() -> None:
    mode = sys.argv[1] if len(sys.argv) > 1 else ""
    if mode == "hello-world":
        t0 = time.perf_counter_ns()
        print("Hello, World!")
        dt = time.perf_counter_ns() - t0
        print("RESULT=hello")
        print(f"WORK_NS={dt}")
    elif mode == "fibonacci":
        n = int(sys.argv[2]) if len(sys.argv) > 2 else 32
        t0 = time.perf_counter_ns()
        r = fibonacci(n)
        dt = time.perf_counter_ns() - t0
        print(f"RESULT={r}")
        print(f"WORK_NS={dt}")
    elif mode == "loops":
        u = int(sys.argv[2]) if len(sys.argv) > 2 else 40
        t0 = time.perf_counter_ns()
        r = loops(u)
        dt = time.perf_counter_ns() - t0
        print(f"RESULT={r}")
        print(f"WORK_NS={dt}")
    elif mode == "levenshtein":
        path = sys.argv[2] if len(sys.argv) > 2 else "benchmarks/data/lev20.txt"
        with open(path, "r", encoding="utf-8") as fh:
            words = [w.encode("utf-8") for w in fh.read().split()]
        t0 = time.perf_counter_ns()
        total = 0
        for x in range(len(words)):
            for y in range(x + 1, len(words)):
                total += lev(words[x], words[y])
        dt = time.perf_counter_ns() - t0
        print(f"RESULT={total}")
        print(f"WORK_NS={dt}")
        print(f"WORDS={len(words)}")
    else:
        sys.exit(2)


if __name__ == "__main__":
    main()
