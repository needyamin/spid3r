package bench;

import com.fasterxml.jackson.databind.JsonNode;
import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.http.MediaType;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.*;

import java.util.LinkedHashMap;
import java.util.Map;

@SpringBootApplication
@RestController
public class SpringBootServer {

    private static long fib(int n) {
        if (n <= 1) return n;
        return fib(n - 1) + fib(n - 2);
    }

    public static void main(String[] args) {
        String port = System.getenv().getOrDefault("PORT", "8080");
        System.setProperty("server.port", port);
        System.setProperty("server.tomcat.max-keep-alive-requests", "-1");
        System.setProperty("server.tomcat.accept-count", "4096");
        System.setProperty("server.tomcat.threads.max", "200");
        System.setProperty("logging.level.root", "WARN");
        SpringApplication.run(SpringBootServer.class, args);
    }

    @GetMapping(value = "/plaintext", produces = "text/plain; charset=utf-8")
    public ResponseEntity<String> plaintext() {
        return ResponseEntity.ok()
                .header("Server", "springboot")
                .body("Hello, World!");
    }

    @GetMapping(value = "/health", produces = "text/plain; charset=utf-8")
    public ResponseEntity<String> health() {
        return ResponseEntity.ok()
                .header("Server", "springboot")
                .body("ok");
    }

    @GetMapping(value = "/json", produces = MediaType.APPLICATION_JSON_VALUE)
    public ResponseEntity<Map<String, Object>> json() {
        Map<String, Object> obj = new LinkedHashMap<>(4);
        obj.put("message", "Hello, World!");
        obj.put("server", "springboot");
        obj.put("ok", Boolean.TRUE);
        obj.put("status", 200);
        return ResponseEntity.ok()
                .header("Server", "springboot")
                .body(obj);
    }

    @GetMapping(value = "/users/{id}", produces = MediaType.APPLICATION_JSON_VALUE)
    public ResponseEntity<Map<String, Object>> user(
            @PathVariable("id") String id,
            @RequestParam(value = "fields", required = false) String fields) {
        String f = (fields == null || fields.isEmpty()) ? "id,name,role" : fields;
        Map<String, Object> obj = new LinkedHashMap<>(4);
        obj.put("id", id);
        obj.put("name", "user_" + id);
        obj.put("role", "member");
        obj.put("fields", f);
        return ResponseEntity.ok()
                .header("Server", "springboot")
                .body(obj);
    }

    @PostMapping(value = "/echo-json", consumes = MediaType.ALL_VALUE, produces = MediaType.APPLICATION_JSON_VALUE)
    public ResponseEntity<Map<String, Object>> echoJson(@RequestBody(required = false) JsonNode node) {
        if (node == null || !node.isObject() || !node.has("user") || !node.has("score")) {
            return ResponseEntity.badRequest()
                    .header("Server", "springboot")
                    .body(Map.of("ok", false, "error", "missing user or score"));
        }
        String user = node.get("user").asText();
        long score = node.get("score").asLong();
        int tagCount = node.has("tags") && node.get("tags").isArray() ? node.get("tags").size() : 0;
        Map<String, Object> obj = new LinkedHashMap<>(4);
        obj.put("echo_user", user);
        obj.put("doubled", score * 2L);
        obj.put("tag_count", tagCount);
        obj.put("ok", Boolean.TRUE);
        return ResponseEntity.ok()
                .header("Server", "springboot")
                .body(obj);
    }

    @GetMapping(value = "/compute", produces = MediaType.APPLICATION_JSON_VALUE)
    public ResponseEntity<Map<String, Object>> compute(
            @RequestParam(value = "n", required = false, defaultValue = "28") String ns) {
        int n = 28;
        try { n = Integer.parseInt(ns); } catch (NumberFormatException ignored) {}
        if (n < 0) n = 0;
        if (n > 34) n = 34;
        long val = fib(n);
        Map<String, Object> obj = new LinkedHashMap<>(3);
        obj.put("n", n);
        obj.put("fib", val);
        obj.put("ok", Boolean.TRUE);
        return ResponseEntity.ok()
                .header("Server", "springboot")
                .body(obj);
    }
}
