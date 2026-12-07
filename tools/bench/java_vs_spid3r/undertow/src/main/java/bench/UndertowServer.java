package bench;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.undertow.Undertow;
import io.undertow.UndertowOptions;
import io.undertow.server.HttpServerExchange;
import io.undertow.util.Headers;
import io.undertow.util.HttpString;
import io.undertow.util.Methods;
import org.xnio.Options;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.time.format.DateTimeFormatter;
import java.util.Deque;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

public final class UndertowServer {
    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final ByteBuffer HELLO_BUF = ByteBuffer.wrap("Hello, World!".getBytes(StandardCharsets.UTF_8));
    private static final ByteBuffer OK_BUF = ByteBuffer.wrap("ok".getBytes(StandardCharsets.UTF_8));
    private static final HttpString HEADER_SERVER = Headers.SERVER;
    private static volatile String cachedDate =
            DateTimeFormatter.RFC_1123_DATE_TIME.format(ZonedDateTime.now(ZoneOffset.UTC));

    private static long fib(int n) {
        if (n <= 1) return n;
        return fib(n - 1) + fib(n - 2);
    }

    public static void main(String[] args) {
        int port = Integer.parseInt(System.getenv().getOrDefault("PORT", "8080"));
        int threads = Runtime.getRuntime().availableProcessors();

        Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "date-ticker");
            t.setDaemon(true);
            return t;
        }).scheduleAtFixedRate(() -> cachedDate =
                DateTimeFormatter.RFC_1123_DATE_TIME.format(ZonedDateTime.now(ZoneOffset.UTC)),
                1, 1, TimeUnit.SECONDS);

        Undertow server = Undertow.builder()
                .addHttpListener(port, "0.0.0.0")
                .setIoThreads(threads)
                .setWorkerThreads(threads * 4)
                .setServerOption(UndertowOptions.ENABLE_HTTP2, false)
                .setServerOption(UndertowOptions.ALWAYS_SET_DATE, false)
                .setSocketOption(Options.BACKLOG, 4096)
                .setSocketOption(Options.TCP_NODELAY, true)
                .setSocketOption(Options.REUSE_ADDRESSES, true)
                .setHandler(UndertowServer::handle)
                .build();
        server.start();
        System.out.println("Undertow (io=" + threads + ") listening on 0.0.0.0:" + port);
    }

    private static void handle(HttpServerExchange ex) throws Exception {
        String path = ex.getRequestPath();
        HttpString method = ex.getRequestMethod();

        if (Methods.GET.equals(method) && "/plaintext".equals(path)) {
            ex.getResponseHeaders()
              .put(Headers.CONTENT_TYPE, "text/plain; charset=utf-8")
              .put(HEADER_SERVER, "undertow")
              .put(Headers.DATE, cachedDate);
            ex.getResponseSender().send(HELLO_BUF.duplicate());
            return;
        }
        if (Methods.GET.equals(method) && "/health".equals(path)) {
            ex.getResponseHeaders()
              .put(Headers.CONTENT_TYPE, "text/plain; charset=utf-8")
              .put(HEADER_SERVER, "undertow")
              .put(Headers.DATE, cachedDate);
            ex.getResponseSender().send(OK_BUF.duplicate());
            return;
        }
        if (Methods.GET.equals(method) && "/json".equals(path)) {
            Map<String, Object> obj = new LinkedHashMap<>(4);
            obj.put("message", "Hello, World!");
            obj.put("server", "undertow");
            obj.put("ok", Boolean.TRUE);
            obj.put("status", 200);
            sendJson(ex, 200, obj);
            return;
        }
        if (Methods.GET.equals(method) && path.startsWith("/users/") && path.indexOf('/', 7) < 0) {
            String uid = path.substring(7);
            String fields = firstParam(ex, "fields");
            if (fields == null || fields.isEmpty()) fields = "id,name,role";
            Map<String, Object> obj = new LinkedHashMap<>(4);
            obj.put("id", uid);
            obj.put("name", "user_" + uid);
            obj.put("role", "member");
            obj.put("fields", fields);
            sendJson(ex, 200, obj);
            return;
        }
        if (Methods.POST.equals(method) && "/echo-json".equals(path)) {
            ex.getRequestReceiver().receiveFullBytes((e, data) -> {
                try {
                    JsonNode node = MAPPER.readTree(data);
                    if (node == null || !node.isObject() || !node.has("user") || !node.has("score")) {
                        sendJson(e, 400, Map.of("ok", false, "error", "missing user or score"));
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
                    sendJson(e, 200, obj);
                } catch (Exception err) {
                    sendJson(e, 400, Map.of("ok", false, "error", "invalid JSON body"));
                }
            });
            return;
        }
        if (Methods.GET.equals(method) && "/compute".equals(path)) {
            int n = 28;
            String ns = firstParam(ex, "n");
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
            sendJson(ex, 200, obj);
            return;
        }
        ex.setStatusCode(404);
        ex.getResponseHeaders()
          .put(Headers.CONTENT_TYPE, "text/plain; charset=utf-8")
          .put(HEADER_SERVER, "undertow")
          .put(Headers.DATE, cachedDate);
        ex.getResponseSender().send("404 Not Found: " + path);
    }

    private static String firstParam(HttpServerExchange ex, String name) {
        Deque<String> vals = ex.getQueryParameters().get(name);
        return vals == null || vals.isEmpty() ? null : vals.peekFirst();
    }

    private static void sendJson(HttpServerExchange ex, int status, Object obj) {
        try {
            byte[] bytes = MAPPER.writeValueAsBytes(obj);
            ex.setStatusCode(status);
            ex.getResponseHeaders()
              .put(Headers.CONTENT_TYPE, "application/json; charset=utf-8")
              .put(HEADER_SERVER, "undertow")
              .put(Headers.DATE, cachedDate);
            ex.getResponseSender().send(ByteBuffer.wrap(bytes));
        } catch (Exception e) {
            ex.setStatusCode(500);
            ex.getResponseSender().send("json error");
        }
    }
}
