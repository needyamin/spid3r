package bench;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.vertx.core.*;
import io.vertx.core.buffer.Buffer;
import io.vertx.core.http.HttpMethod;
import io.vertx.core.http.HttpServer;
import io.vertx.core.http.HttpServerOptions;
import io.vertx.core.http.HttpServerRequest;

import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.time.format.DateTimeFormatter;
import java.util.LinkedHashMap;
import java.util.Map;

public final class VertxServer extends AbstractVerticle {
    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final Buffer HELLO_BUF = Buffer.buffer("Hello, World!");
    private static final Buffer OK_BUF = Buffer.buffer("ok");
    private static volatile String cachedDate =
            DateTimeFormatter.RFC_1123_DATE_TIME.format(ZonedDateTime.now(ZoneOffset.UTC));

    private static long fib(int n) {
        if (n <= 1) return n;
        return fib(n - 1) + fib(n - 2);
    }

    public static void main(String[] args) {
        int threads = Runtime.getRuntime().availableProcessors();
        VertxOptions vopts = new VertxOptions()
                .setPreferNativeTransport(true)
                .setEventLoopPoolSize(threads);
        Vertx vertx = Vertx.vertx(vopts);
        vertx.setPeriodic(1000, id -> cachedDate =
                DateTimeFormatter.RFC_1123_DATE_TIME.format(ZonedDateTime.now(ZoneOffset.UTC)));
        vertx.deployVerticle(VertxServer.class, new DeploymentOptions().setInstances(threads), res -> {
            if (res.succeeded()) {
                System.out.println("Vert.x (instances=" + threads + ", native=" + vertx.isNativeTransportEnabled() + ") ready");
            } else {
                res.cause().printStackTrace();
                System.exit(1);
            }
        });
    }

    @Override
    public void start(Promise<Void> startPromise) {
        int port = Integer.parseInt(System.getenv().getOrDefault("PORT", "8080"));
        HttpServerOptions opts = new HttpServerOptions()
                .setReusePort(true)
                .setReuseAddress(true)
                .setTcpNoDelay(true)
                .setTcpKeepAlive(true)
                .setAcceptBacklog(4096)
                .setHttp2ClearTextEnabled(false);

        HttpServer server = vertx.createHttpServer(opts);
        server.requestHandler(this::handle);
        server.listen(port, "0.0.0.0", ar -> {
            if (ar.succeeded()) startPromise.complete();
            else startPromise.fail(ar.cause());
        });
    }

    private void handle(HttpServerRequest req) {
        String path = req.path();
        HttpMethod method = req.method();
        if (method == HttpMethod.GET && "/plaintext".equals(path)) {
            req.response()
               .putHeader("content-type", "text/plain; charset=utf-8")
               .putHeader("server", "vertx")
               .putHeader("date", cachedDate)
               .end(HELLO_BUF);
            return;
        }
        if (method == HttpMethod.GET && "/health".equals(path)) {
            req.response()
               .putHeader("content-type", "text/plain; charset=utf-8")
               .putHeader("server", "vertx")
               .putHeader("date", cachedDate)
               .end(OK_BUF);
            return;
        }
        if (method == HttpMethod.GET && "/json".equals(path)) {
            Map<String, Object> obj = new LinkedHashMap<>(4);
            obj.put("message", "Hello, World!");
            obj.put("server", "vertx");
            obj.put("ok", Boolean.TRUE);
            obj.put("status", 200);
            sendJson(req, 200, obj);
            return;
        }
        if (method == HttpMethod.GET && path.startsWith("/users/") && path.indexOf('/', 7) < 0) {
            String uid = path.substring(7);
            String fields = req.getParam("fields");
            if (fields == null || fields.isEmpty()) fields = "id,name,role";
            Map<String, Object> obj = new LinkedHashMap<>(4);
            obj.put("id", uid);
            obj.put("name", "user_" + uid);
            obj.put("role", "member");
            obj.put("fields", fields);
            sendJson(req, 200, obj);
            return;
        }
        if (method == HttpMethod.POST && "/echo-json".equals(path)) {
            req.bodyHandler(buf -> {
                try {
                    JsonNode node = MAPPER.readTree(buf.getBytes());
                    if (node == null || !node.isObject() || !node.has("user") || !node.has("score")) {
                        sendJson(req, 400, Map.of("ok", false, "error", "missing user or score"));
                        return;
                    }
                    String user = node.get("user").asText();
                    long score = node.get("score").asLong();
                    int tagCount = node.has("tags") && node.get("tags").isArray() ? node.get("tags").size() : 0;
                    Map<String, Object> obj = new LinkedHashMap<>(4);
                    obj.put("echo_user", user);
                    obj.put("doubled", score * 2L);
                    obj.put("tag_count", tagCount);
                    obj.put("ok", Boolean.TRUE);
                    sendJson(req, 200, obj);
                } catch (Exception e) {
                    sendJson(req, 400, Map.of("ok", false, "error", "invalid JSON body"));
                }
            });
            return;
        }
        if (method == HttpMethod.GET && "/compute".equals(path)) {
            int n = 28;
            String ns = req.getParam("n");
            if (ns != null) {
                try { n = Integer.parseInt(ns); } catch (NumberFormatException ignored) {}
            }
            if (n < 0) n = 0;
            if (n > 34) n = 34;
            long val = fib(n);
            Map<String, Object> obj = new LinkedHashMap<>(3);
            obj.put("n", n);
            obj.put("fib", val);
            obj.put("ok", Boolean.TRUE);
            sendJson(req, 200, obj);
            return;
        }
        req.response()
           .setStatusCode(404)
           .putHeader("content-type", "text/plain; charset=utf-8")
           .putHeader("server", "vertx")
           .putHeader("date", cachedDate)
           .end("404 Not Found: " + path);
    }

    private static void sendJson(HttpServerRequest req, int status, Object obj) {
        try {
            byte[] bytes = MAPPER.writeValueAsBytes(obj);
            req.response()
               .setStatusCode(status)
               .putHeader("content-type", "application/json; charset=utf-8")
               .putHeader("server", "vertx")
               .putHeader("date", cachedDate)
               .end(Buffer.buffer(bytes));
        } catch (Exception e) {
            req.response().setStatusCode(500).end("json error");
        }
    }
}
