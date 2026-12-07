#define _GNU_SOURCE
#include <arpa/inet.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define MAX_EVENTS 512
#define RBUF_CAP   65536
/* Fine histogram: 0..10000 us in 10 us buckets (1000), 10..1000 ms in 1 ms buckets (990), overflow (1) */
#define HIST_FINE_MAX_US 10000
#define HIST_FINE_STEP   10
#define HIST_FINE_N      (HIST_FINE_MAX_US / HIST_FINE_STEP)
#define HIST_COARSE_N    1000
#define HIST_TOTAL       (HIST_FINE_N + HIST_COARSE_N + 1)

static inline uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static inline void hist_add(uint64_t *h, uint64_t us) {
    if (us < HIST_FINE_MAX_US) {
        h[us / HIST_FINE_STEP]++;
    } else {
        uint64_t ms = (us - HIST_FINE_MAX_US) / 1000;
        if (ms < HIST_COARSE_N) h[HIST_FINE_N + ms]++;
        else h[HIST_FINE_N + HIST_COARSE_N]++;
    }
}

static double hist_percentile_ms(const uint64_t *h, uint64_t total, double pct) {
    if (total == 0) return 0.0;
    uint64_t target = (uint64_t)((double)total * pct);
    if (target >= total) target = total - 1;
    uint64_t acc = 0;
    for (int i = 0; i < HIST_TOTAL; i++) {
        acc += h[i];
        if (acc > target) {
            if (i < HIST_FINE_N) {
                return ((double)(i * HIST_FINE_STEP + HIST_FINE_STEP / 2)) / 1000.0;
            } else if (i < HIST_FINE_N + HIST_COARSE_N) {
                return 10.0 + (double)(i - HIST_FINE_N) + 0.5;
            } else {
                return 1010.0;
            }
        }
    }
    return 0.0;
}

typedef struct {
    char host[128];
    int port;
    char method[16];
    char path[256];
    char body[2048];
    char content_type[128];
    int conns;
    int threads;
    int duration_s;
    int warmup_s;
    int pipeline;
    int noka;
    int idle_probe;
    int probes;
    struct sockaddr_storage addr;
    socklen_t addrlen;
    char *req_buf;
    size_t req_len;
} Config;

typedef struct {
    int fd;
    int connecting;
    size_t write_off;
    size_t rlen;
    uint64_t req_start_ns;
    int inflight;
    char rbuf[RBUF_CAP];
} Conn;

typedef struct {
    const Config *cfg;
    int tid;
    int my_conns;
    uint64_t ok_2xx;
    uint64_t status_other;
    uint64_t errors;
    uint64_t bytes_rx;
    uint64_t max_us;
    uint64_t hist[HIST_TOTAL];
    double elapsed_s;
} Worker;

static int resolve_target(Config *cfg) {
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    char pstr[16];
    snprintf(pstr, sizeof(pstr), "%d", cfg->port);
    if (getaddrinfo(cfg->host, pstr, &hints, &res) != 0 || !res) {
        return -1;
    }
    memcpy(&cfg->addr, res->ai_addr, res->ai_addrlen);
    cfg->addrlen = res->ai_addrlen;
    freeaddrinfo(res);
    return 0;
}

static int ci_prefix(const char *s, size_t n, const char *lit) {
    size_t l = strlen(lit);
    if (n < l) return 0;
    for (size_t i = 0; i < l; i++) {
        if (tolower((unsigned char)s[i]) != tolower((unsigned char)lit[i])) return 0;
    }
    return 1;
}

/* Parse one complete HTTP/1.x response starting at buf[0..len].
 * Returns: >0 = total bytes consumed, 0 = incomplete, -1 = malformed. */
static ssize_t parse_http_response(const char *buf, size_t len, int *out_status) {
    const char *hdr_end = NULL;
    for (size_t i = 0; i + 3 < len; i++) {
        if (buf[i] == '\r' && buf[i+1] == '\n' && buf[i+2] == '\r' && buf[i+3] == '\n') {
            hdr_end = buf + i;
            break;
        }
    }
    if (!hdr_end) return 0;
    size_t head_len = (size_t)(hdr_end - buf) + 4;
    if (len < 12 || memcmp(buf, "HTTP/1.", 7) != 0) return -1;
    int status = atoi(buf + 9);
    *out_status = status;

    int is_chunked = 0;
    ssize_t content_len = -1;

    const char *p = memchr(buf, '\n', head_len);
    if (!p) return -1;
    p++;
    while (p < hdr_end) {
        const char *eol = memchr(p, '\n', (size_t)(hdr_end - p) + 2);
        if (!eol) break;
        size_t llen = (size_t)(eol - p);
        if (llen > 0 && p[llen - 1] == '\r') llen--;
        if (ci_prefix(p, llen, "content-length:")) {
            const char *v = p + 15;
            while (v < p + llen && (*v == ' ' || *v == '\t')) v++;
            content_len = (ssize_t)strtoull(v, NULL, 10);
        } else if (ci_prefix(p, llen, "transfer-encoding:")) {
            for (size_t k = 18; k + 7 <= llen; k++) {
                if (ci_prefix(p + k, llen - k, "chunked")) {
                    is_chunked = 1;
                    break;
                }
            }
        }
        p = eol + 1;
    }

    if (is_chunked) {
        size_t pos = head_len;
        while (1) {
            const char *crlf = NULL;
            for (size_t i = pos; i + 1 < len; i++) {
                if (buf[i] == '\r' && buf[i+1] == '\n') { crlf = buf + i; break; }
            }
            if (!crlf) return 0;
            size_t csz = (size_t)strtoull(buf + pos, NULL, 16);
            pos = (size_t)(crlf - buf) + 2;
            if (csz == 0) {
                if (pos + 2 > len) return 0;
                return (ssize_t)(pos + 2);
            }
            if (pos + csz + 2 > len) return 0;
            pos += csz + 2;
        }
    }

    if (content_len < 0) content_len = 0;
    size_t total = head_len + (size_t)content_len;
    if (len < total) return 0;
    return (ssize_t)total;
}

static int start_conn(int epfd, Conn *c, const Config *cfg) {
    int fd = socket(cfg->addr.ss_family, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));

    c->fd = fd;
    c->write_off = 0;
    c->rlen = 0;
    c->inflight = 0;
    c->req_start_ns = now_ns();

    int rc = connect(fd, (const struct sockaddr *)&cfg->addr, cfg->addrlen);
    if (rc == 0) {
        c->connecting = 0;
    } else if (errno == EINPROGRESS) {
        c->connecting = 1;
    } else {
        close(fd);
        c->fd = -1;
        return -1;
    }
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLOUT | EPOLLIN | EPOLLRDHUP | EPOLLERR;
    ev.data.ptr = c;
    if (epoll_ctl(epfd, EPOLL_CTL_ADD, fd, &ev) != 0) {
        close(fd);
        c->fd = -1;
        return -1;
    }
    return 0;
}

static void reset_conn(int epfd, Conn *c, const Config *cfg, Worker *w, int count_err, int measure) {
    if (c->fd >= 0) {
        epoll_ctl(epfd, EPOLL_CTL_DEL, c->fd, NULL);
        close(c->fd);
        c->fd = -1;
    }
    if (count_err && measure) w->errors++;
    start_conn(epfd, c, cfg);
}

static void *worker_main(void *arg) {
    Worker *w = (Worker *)arg;
    const Config *cfg = w->cfg;
    int epfd = epoll_create1(EPOLL_CLOEXEC);
    Conn *conns = calloc((size_t)w->my_conns, sizeof(Conn));
    for (int i = 0; i < w->my_conns; i++) {
        conns[i].fd = -1;
        start_conn(epfd, &conns[i], cfg);
    }

    uint64_t t_start = now_ns();
    uint64_t t_measure = t_start + (uint64_t)cfg->warmup_s * 1000000000ULL;
    uint64_t t_end = t_measure + (uint64_t)cfg->duration_s * 1000000000ULL;

    struct epoll_event events[MAX_EVENTS];
    while (1) {
        uint64_t now = now_ns();
        if (now >= t_end) break;
        int measure = (now >= t_measure);
        int wait_ms = 50;
        int n = epoll_wait(epfd, events, MAX_EVENTS, wait_ms);
        now = now_ns();
        measure = (now >= t_measure && now < t_end);
        for (int i = 0; i < n; i++) {
            Conn *c = (Conn *)events[i].data.ptr;
            uint32_t ev = events[i].events;
            if (c->fd < 0) continue;

            if (ev & EPOLLERR) {
                reset_conn(epfd, c, cfg, w, 1, measure);
                continue;
            }
            if (c->connecting && (ev & EPOLLOUT)) {
                int so_err = 0;
                socklen_t slen = sizeof(so_err);
                if (getsockopt(c->fd, SOL_SOCKET, SO_ERROR, &so_err, &slen) != 0 || so_err != 0) {
                    reset_conn(epfd, c, cfg, w, 1, measure);
                    continue;
                }
                c->connecting = 0;
            }

            if ((ev & EPOLLOUT) && c->inflight == 0) {
                if (c->write_off == 0) c->req_start_ns = now;
                while (c->write_off < cfg->req_len) {
                    ssize_t wn = send(c->fd, cfg->req_buf + c->write_off, cfg->req_len - c->write_off, MSG_NOSIGNAL);
                    if (wn > 0) {
                        c->write_off += (size_t)wn;
                    } else if (wn < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                        break;
                    } else {
                        reset_conn(epfd, c, cfg, w, 1, measure);
                        goto next_ev;
                    }
                }
                if (c->write_off == cfg->req_len) {
                    c->write_off = 0;
                    c->inflight = cfg->pipeline;
                    struct epoll_event mod;
                    mod.events = EPOLLIN | EPOLLRDHUP | EPOLLERR;
                    mod.data.ptr = c;
                    epoll_ctl(epfd, EPOLL_CTL_MOD, c->fd, &mod);
                }
            }

            if (ev & (EPOLLIN | EPOLLRDHUP)) {
                int closed = 0;
                while (1) {
                    if (c->rlen >= RBUF_CAP) {
                        reset_conn(epfd, c, cfg, w, 1, measure);
                        goto next_ev;
                    }
                    ssize_t rn = recv(c->fd, c->rbuf + c->rlen, RBUF_CAP - c->rlen, 0);
                    if (rn > 0) {
                        c->rlen += (size_t)rn;
                        if (measure) w->bytes_rx += (uint64_t)rn;
                    } else if (rn == 0) {
                        closed = 1;
                        break;
                    } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
                        break;
                    } else {
                        reset_conn(epfd, c, cfg, w, 1, measure);
                        goto next_ev;
                    }
                }

                size_t consumed_total = 0;
                while (c->inflight > 0 && consumed_total < c->rlen) {
                    int status = 0;
                    ssize_t used = parse_http_response(c->rbuf + consumed_total, c->rlen - consumed_total, &status);
                    if (used < 0) {
                        reset_conn(epfd, c, cfg, w, 1, measure);
                        goto next_ev;
                    }
                    if (used == 0) break;
                    consumed_total += (size_t)used;
                    c->inflight--;
                    if (measure) {
                        if (status >= 200 && status < 300) w->ok_2xx++;
                        else w->status_other++;
                    }
                }
                if (consumed_total > 0) {
                    if (consumed_total < c->rlen) {
                        memmove(c->rbuf, c->rbuf + consumed_total, c->rlen - consumed_total);
                    }
                    c->rlen -= consumed_total;
                }

                if (c->inflight == 0) {
                    if (measure) {
                        uint64_t lat_us = (now_ns() - c->req_start_ns) / 1000ULL;
                        hist_add(w->hist, lat_us);
                        if (lat_us > w->max_us) w->max_us = lat_us;
                    }
                    if (cfg->noka || closed) {
                        reset_conn(epfd, c, cfg, w, 0, measure);
                    } else {
                        /* Immediately try sending next batch without waiting for epoll roundtrip */
                        c->req_start_ns = now_ns();
                        while (c->write_off < cfg->req_len) {
                            ssize_t wn = send(c->fd, cfg->req_buf + c->write_off, cfg->req_len - c->write_off, MSG_NOSIGNAL);
                            if (wn > 0) {
                                c->write_off += (size_t)wn;
                            } else if (wn < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                                break;
                            } else {
                                reset_conn(epfd, c, cfg, w, 1, measure);
                                goto next_ev;
                            }
                        }
                        if (c->write_off == cfg->req_len) {
                            c->write_off = 0;
                            c->inflight = cfg->pipeline;
                        } else {
                            struct epoll_event mod;
                            mod.events = EPOLLOUT | EPOLLIN | EPOLLRDHUP | EPOLLERR;
                            mod.data.ptr = c;
                            epoll_ctl(epfd, EPOLL_CTL_MOD, c->fd, &mod);
                        }
                    }
                } else if (closed) {
                    reset_conn(epfd, c, cfg, w, 1, measure);
                }
            }
        next_ev:;
        }
    }

    uint64_t t_done = now_ns();
    w->elapsed_s = (double)(t_done - t_measure) / 1e9;
    for (int i = 0; i < w->my_conns; i++) {
        if (conns[i].fd >= 0) close(conns[i].fd);
    }
    free(conns);
    close(epfd);
    return NULL;
}

static int run_idle_probe(const Config *cfg) {
    int n_idle = cfg->idle_probe;
    int *fds = calloc((size_t)n_idle, sizeof(int));
    int opened = 0;
    const char *ka_req = "GET /health HTTP/1.1\r\nHost: bench\r\nConnection: keep-alive\r\n\r\n";
    size_t ka_len = strlen(ka_req);
    char tmp[4096];

    for (int i = 0; i < n_idle; i++) {
        int fd = socket(cfg->addr.ss_family, SOCK_STREAM, 0);
        if (fd < 0) { fds[i] = -1; continue; }
        struct timeval tv = { .tv_sec = 5, .tv_usec = 0 };
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
        if (connect(fd, (const struct sockaddr *)&cfg->addr, cfg->addrlen) != 0) {
            close(fd);
            fds[i] = -1;
            continue;
        }
        /* Prime every other idle socket with one keep-alive request so both silent & keep-alive-idle states are tested */
        if (i % 2 == 0) {
            if (send(fd, ka_req, ka_len, MSG_NOSIGNAL) == (ssize_t)ka_len) {
                ssize_t r = recv(fd, tmp, sizeof(tmp), 0);
                (void)r;
            }
        }
        fds[i] = fd;
        opened++;
    }

    usleep(250000); /* 250 ms settle */

    int ok_probes = 0;
    double lats[256];
    int n_probes = cfg->probes > 256 ? 256 : cfg->probes;
    for (int p = 0; p < n_probes; p++) {
        uint64_t t0 = now_ns();
        int fd = socket(cfg->addr.ss_family, SOCK_STREAM, 0);
        struct timeval tv = { .tv_sec = 3, .tv_usec = 0 };
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
        int ok = 0;
        if (fd >= 0 && connect(fd, (const struct sockaddr *)&cfg->addr, cfg->addrlen) == 0) {
            const char *req = "GET /health HTTP/1.1\r\nHost: bench\r\nConnection: close\r\n\r\n";
            if (send(fd, req, strlen(req), MSG_NOSIGNAL) > 0) {
                ssize_t r = recv(fd, tmp, sizeof(tmp) - 1, 0);
                if (r > 0) {
                    tmp[r] = 0;
                    if (strstr(tmp, "200") != NULL) ok = 1;
                }
            }
        }
        if (fd >= 0) close(fd);
        double ms = (double)(now_ns() - t0) / 1e6;
        lats[p] = ms;
        if (ok) ok_probes++;
    }

    /* Wake-up test on an idle keep-alive socket */
    int wake_ok = 0;
    if (opened > 0 && fds[0] >= 0) {
        if (send(fds[0], ka_req, ka_len, MSG_NOSIGNAL) == (ssize_t)ka_len) {
            ssize_t r = recv(fds[0], tmp, sizeof(tmp) - 1, 0);
            if (r > 0) {
                tmp[r] = 0;
                if (strstr(tmp, "200") != NULL) wake_ok = 1;
            }
        }
    }

    for (int i = 0; i < n_idle; i++) {
        if (fds[i] >= 0) close(fds[i]);
    }
    free(fds);

    /* Sort latencies */
    for (int i = 0; i < n_probes; i++) {
        for (int j = i + 1; j < n_probes; j++) {
            if (lats[j] < lats[i]) { double t = lats[i]; lats[i] = lats[j]; lats[j] = t; }
        }
    }
    double p50 = n_probes > 0 ? lats[n_probes / 2] : 0.0;
    double max_ms = n_probes > 0 ? lats[n_probes - 1] : 0.0;

    printf("{\"idle_opened\":%d,\"idle_target\":%d,\"probes_ok\":%d,\"probes_total\":%d,\"probe_p50_ms\":%.3f,\"probe_max_ms\":%.3f,\"wake_ok\":%s}\n",
           opened, n_idle, ok_probes, n_probes, p50, max_ms, wake_ok ? "true" : "false");
    return (opened == n_idle && ok_probes == n_probes && wake_ok) ? 0 : 1;
}

int main(int argc, char **argv) {
    signal(SIGPIPE, SIG_IGN);
    Config cfg;
    memset(&cfg, 0, sizeof(cfg));
    strcpy(cfg.host, "127.0.0.1");
    cfg.port = 8080;
    strcpy(cfg.method, "GET");
    strcpy(cfg.path, "/plaintext");
    strcpy(cfg.content_type, "application/json");
    cfg.conns = 64;
    cfg.threads = 4;
    cfg.duration_s = 5;
    cfg.warmup_s = 1;
    cfg.pipeline = 1;
    cfg.noka = 0;
    cfg.idle_probe = 0;
    cfg.probes = 20;

    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--host") && i + 1 < argc) strncpy(cfg.host, argv[++i], sizeof(cfg.host) - 1);
        else if (!strcmp(argv[i], "--port") && i + 1 < argc) cfg.port = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--method") && i + 1 < argc) strncpy(cfg.method, argv[++i], sizeof(cfg.method) - 1);
        else if (!strcmp(argv[i], "--path") && i + 1 < argc) strncpy(cfg.path, argv[++i], sizeof(cfg.path) - 1);
        else if (!strcmp(argv[i], "--body") && i + 1 < argc) strncpy(cfg.body, argv[++i], sizeof(cfg.body) - 1);
        else if (!strcmp(argv[i], "--conns") && i + 1 < argc) cfg.conns = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--threads") && i + 1 < argc) cfg.threads = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--duration") && i + 1 < argc) cfg.duration_s = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--warmup") && i + 1 < argc) cfg.warmup_s = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--pipeline") && i + 1 < argc) cfg.pipeline = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--noka")) cfg.noka = 1;
        else if (!strcmp(argv[i], "--idle-probe") && i + 1 < argc) cfg.idle_probe = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--probes") && i + 1 < argc) cfg.probes = atoi(argv[++i]);
    }
    if (cfg.noka) cfg.pipeline = 1;
    if (cfg.pipeline < 1) cfg.pipeline = 1;
    if (cfg.threads < 1) cfg.threads = 1;
    if (cfg.conns < cfg.threads) cfg.threads = cfg.conns;

    if (resolve_target(&cfg) != 0) {
        fprintf(stderr, "resolve failed for %s:%d\n", cfg.host, cfg.port);
        return 2;
    }
    if (cfg.idle_probe > 0) {
        return run_idle_probe(&cfg);
    }

    char single[4096];
    size_t body_len = strlen(cfg.body);
    int slen;
    if (body_len > 0) {
        slen = snprintf(single, sizeof(single),
                        "%s %s HTTP/1.1\r\nHost: %s:%d\r\nContent-Type: %s\r\nContent-Length: %zu\r\nConnection: %s\r\n\r\n%s",
                        cfg.method, cfg.path, cfg.host, cfg.port, cfg.content_type, body_len,
                        cfg.noka ? "close" : "keep-alive", cfg.body);
    } else {
        slen = snprintf(single, sizeof(single),
                        "%s %s HTTP/1.1\r\nHost: %s:%d\r\nConnection: %s\r\n\r\n",
                        cfg.method, cfg.path, cfg.host, cfg.port,
                        cfg.noka ? "close" : "keep-alive");
    }
    cfg.req_len = (size_t)slen * (size_t)cfg.pipeline;
    cfg.req_buf = malloc(cfg.req_len + 1);
    for (int p = 0; p < cfg.pipeline; p++) {
        memcpy(cfg.req_buf + (size_t)p * (size_t)slen, single, (size_t)slen);
    }

    Worker *workers = calloc((size_t)cfg.threads, sizeof(Worker));
    pthread_t *tids = calloc((size_t)cfg.threads, sizeof(pthread_t));
    int base = cfg.conns / cfg.threads;
    int rem = cfg.conns % cfg.threads;
    for (int i = 0; i < cfg.threads; i++) {
        workers[i].cfg = &cfg;
        workers[i].tid = i;
        workers[i].my_conns = base + (i < rem ? 1 : 0);
        pthread_create(&tids[i], NULL, worker_main, &workers[i]);
    }
    for (int i = 0; i < cfg.threads; i++) {
        pthread_join(tids[i], NULL);
    }

    uint64_t ok_2xx = 0, other = 0, errs = 0, rx = 0, max_us = 0, samples = 0;
    uint64_t merged[HIST_TOTAL];
    memset(merged, 0, sizeof(merged));
    double elapsed_sum = 0.0;
    for (int i = 0; i < cfg.threads; i++) {
        ok_2xx += workers[i].ok_2xx;
        other += workers[i].status_other;
        errs += workers[i].errors;
        rx += workers[i].bytes_rx;
        if (workers[i].max_us > max_us) max_us = workers[i].max_us;
        elapsed_sum += workers[i].elapsed_s;
        for (int b = 0; b < HIST_TOTAL; b++) {
            merged[b] += workers[i].hist[b];
            samples += workers[i].hist[b];
        }
    }
    double elapsed = elapsed_sum / (double)cfg.threads;
    double rps = elapsed > 0 ? ((double)ok_2xx / elapsed) : 0.0;
    double p50 = hist_percentile_ms(merged, samples, 0.50);
    double p95 = hist_percentile_ms(merged, samples, 0.95);
    double p99 = hist_percentile_ms(merged, samples, 0.99);
    double max_ms = (double)max_us / 1000.0;

    printf("{\"rps\":%.1f,\"ok_2xx\":%llu,\"status_other\":%llu,\"errors\":%llu,\"bytes_rx\":%llu,\"elapsed_s\":%.3f,\"p50_ms\":%.3f,\"p95_ms\":%.3f,\"p99_ms\":%.3f,\"max_ms\":%.3f}\n",
           rps,
           (unsigned long long)ok_2xx,
           (unsigned long long)other,
           (unsigned long long)errs,
           (unsigned long long)rx,
           elapsed,
           p50, p95, p99, max_ms);

    free(workers);
    free(tids);
    free(cfg.req_buf);
    return 0;
}
