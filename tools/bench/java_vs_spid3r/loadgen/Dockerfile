FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
      gcc libc6-dev python3 strace curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /bench
COPY bench_http.c /bench/bench_http.c
RUN gcc -O3 -pthread -Wall -Wextra -o /usr/local/bin/bench_http /bench/bench_http.c

ENTRYPOINT ["/usr/local/bin/bench_http"]
