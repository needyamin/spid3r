package bench;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.activej.bytebuf.ByteBuf;
import io.activej.config.Config;
import io.activej.http.*;
import io.activej.inject.annotation.Provides;
import io.activej.inject.module.Module;
import io.activej.inject.module.ModuleBuilder;
import io.activej.launchers.http.MultithreadedHttpServerLauncher;
import io.activej.promise.Promise;
import io.activej.worker.annotation.Worker;

import java.nio.charset.StandardCharsets;
import java.util.LinkedHashMap;
import java.util.Map;

public final class ActivejServer extends MultithreadedHttpServerLauncher {
    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final byte[] HELLO_BYTES = "Hello, World!".getBytes(StandardCharsets.UTF_8);
    private static final byte[] OK_BYTES = "ok".getBytes(StandardCharsets.UTF_8);
    private static final HttpHeaderValue CT_TEXT = HttpHeaderValue.ofContentType(ContentType.of(MediaTypes.PLAIN_TEXT, StandardCharsets.UTF_8));
    private static final HttpHeaderValue CT_JSON = HttpHeaderValue.ofContentType(ContentType.of(MediaTypes.JSON, StandardCharsets.UTF_8));
    private static final HttpHeaderValue SERVER_VAL = HttpHeaderValue.of("activej");

    private static long fib(int n) {
        if (n <= 1) return n;
        return fib(n - 1) + fib(n - 2);
    }

    @Override
    protected Module getOverrideModule() {
        String port = System.getenv().getOrDefault("PORT", "8080");
        int workers = Runtime.getRuntime().availableProcessors();
        Config cfg = Config.create()
                .with("http.listenAddresses", "0.0.0.0:" + port)
                .with("http.socketSettings.tcpNoDelay", "true")
                .with("http.socketSettings.reuseAddress", "true")
                .with("workers", String.valueOf(workers));
        return ModuleBuilder.create().bind(Config.class).toInstance(cfg).build();
    }

    @Provides
    @Worker
    AsyncServlet servlet() {
        return req -> {
            HttpMethod method = req.getMethod();
            String path = req.getPath();

            if (method == HttpMethod.GET && "/plaintext".equals(path)) {
                return Promise.of(HttpResponse.ok200()
                        .withHeader(HttpHeaders.CONTENT_TYPE, CT_TEXT)
                        .withHeader(HttpHeaders.SERVER, SERVER_VAL)
                        .withBody(HELLO_BYTES));
            }
            if (method == HttpMethod.GET && "/health".equals(path)) {
                return Promise.of(HttpResponse.ok200()
                        .withHeader(HttpHeaders.CONTENT_TYPE, CT_TEXT)
                        .withHeader(HttpHeaders.SERVER, SERVER_VAL)
                        .withBody(OK_BYTES));
            }
            if (method == HttpMethod.GET && "/json".equals(path)) {
                Map<String, Object> obj = new LinkedHashMap<>(4);
                obj.put("message", "Hello, World!");
                obj.put("server", "activej");
                obj.put("ok", Boolean.TRUE);
                obj.put("status", 200);
                return Promise.of(jsonResp(200, obj));
            }
            if (method == HttpMethod.GET && path.startsWith("/users/") && path.indexOf('/', 7) < 0) {
                String uid = path.substring(7);
                String fields = req.getQueryParameter("fields");
                if (fields == null || fields.isEmpty()) fields = "id,name,role";
                Map<String, Object> obj = new LinkedHashMap<>(4);
                obj.put("id", uid);
                obj.put("name", "user_" + uid);
                obj.put("role", "member");
                obj.put("fields", fields);
                return Promise.of(jsonResp(200, obj));
            }
            if (method == HttpMethod.POST && "/echo-json".equals(path)) {
                return req.loadBody().map(bodyBuf -> {
                    try {
                        String rawStr = bodyBuf.getString(StandardCharsets.UTF_8);
                        JsonNode node = MAPPER.readTree(rawStr);
                        if (node == null || !node.isObject() || !node.has("user") || !node.has("score")) {
                            return jsonResp(400, Map.of("ok", false, "error", "missing user or score"));
                        }
                        String user = node.get("user").asText();
                        long score = node.get("score").asLong();
                        int tagCount = node.has("tags") && node.get("tags").isArray() ? node.get("tags").size() : 0;
                        Map<String, Object> obj = new LinkedHashMap<>(4);
                        obj.put("echo_user", user);
                        obj.put("doubled", score * 2L);
                        obj.put("tag_count", tagCount);
                        obj.put("ok", Boolean.TRUE);
                        return jsonResp(200, obj);
                    } catch (Exception e) {
                        return jsonResp(400, Map.of("ok", false, "error", "invalid JSON body: " + e.getMessage()));
                    }
                });
            }
            if (method == HttpMethod.GET && "/compute".equals(path)) {
                int n = 28;
                String ns = req.getQueryParameter("n");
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
                return Promise.of(jsonResp(200, obj));
            }
            return Promise.of(HttpResponse.ofCode(404)
                    .withHeader(HttpHeaders.CONTENT_TYPE, CT_TEXT)
                    .withHeader(HttpHeaders.SERVER, SERVER_VAL)
                    .withPlainText("404 Not Found: " + path));
        };
    }

    private static HttpResponse jsonResp(int status, Object obj) {
        try {
            byte[] bytes = MAPPER.writeValueAsBytes(obj);
            return HttpResponse.ofCode(status)
                    .withHeader(HttpHeaders.CONTENT_TYPE, CT_JSON)
                    .withHeader(HttpHeaders.SERVER, SERVER_VAL)
                    .withBody(ByteBuf.wrapForReading(bytes));
        } catch (Exception e) {
            return HttpResponse.ofCode(500).withPlainText("json error");
        }
    }

    public static void main(String[] args) throws Exception {
        new ActivejServer().launch(args);
    }
}
