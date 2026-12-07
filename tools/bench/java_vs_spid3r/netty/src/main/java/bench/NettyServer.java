package bench;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.netty.bootstrap.ServerBootstrap;
import io.netty.buffer.ByteBuf;
import io.netty.buffer.Unpooled;
import io.netty.channel.*;
import io.netty.channel.epoll.*;
import io.netty.channel.nio.NioEventLoopGroup;
import io.netty.channel.socket.SocketChannel;
import io.netty.channel.socket.nio.NioServerSocketChannel;
import io.netty.handler.codec.http.*;
import io.netty.util.AsciiString;

import java.nio.charset.StandardCharsets;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.time.format.DateTimeFormatter;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

public final class NettyServer {
    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final AsciiString CONTENT_TYPE_TEXT = AsciiString.cached("text/plain; charset=utf-8");
    private static final AsciiString CONTENT_TYPE_JSON = AsciiString.cached("application/json; charset=utf-8");
    private static final AsciiString SERVER_NAME = AsciiString.cached("netty");
    private static final byte[] HELLO_BYTES = "Hello, World!".getBytes(StandardCharsets.UTF_8);
    private static final byte[] OK_BYTES = "ok".getBytes(StandardCharsets.UTF_8);
    private static volatile AsciiString cachedDate = AsciiString.cached(
            DateTimeFormatter.RFC_1123_DATE_TIME.format(ZonedDateTime.now(ZoneOffset.UTC)));

    private static long fib(int n) {
        if (n <= 1) return n;
        return fib(n - 1) + fib(n - 2);
    }

    public static void main(String[] args) throws Exception {
        int port = Integer.parseInt(System.getenv().getOrDefault("PORT", "8080"));
        boolean useEpoll = Epoll.isAvailable();
        int threads = Runtime.getRuntime().availableProcessors();

        Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "date-ticker");
            t.setDaemon(true);
            return t;
        }).scheduleAtFixedRate(() -> cachedDate = AsciiString.cached(
                DateTimeFormatter.RFC_1123_DATE_TIME.format(ZonedDateTime.now(ZoneOffset.UTC))),
                1, 1, TimeUnit.SECONDS);

        EventLoopGroup group = useEpoll ? new EpollEventLoopGroup(threads) : new NioEventLoopGroup(threads);
        try {
            ServerBootstrap b = new ServerBootstrap();
            b.group(group)
             .channel(useEpoll ? EpollServerSocketChannel.class : NioServerSocketChannel.class)
             .option(ChannelOption.SO_BACKLOG, 4096)
             .option(ChannelOption.SO_REUSEADDR, true)
             .childOption(ChannelOption.TCP_NODELAY, true)
             .childOption(ChannelOption.SO_KEEPALIVE, true)
             .childHandler(new ChannelInitializer<SocketChannel>() {
                 @Override
                 protected void initChannel(SocketChannel ch) {
                     ChannelPipeline p = ch.pipeline();
                     p.addLast(new HttpServerCodec(4096, 8192, 8192, false));
                     p.addLast(new HttpObjectAggregator(1024 * 1024));
                     p.addLast(new BenchHandler());
                 }
             });
            if (useEpoll) {
                b.option(EpollChannelOption.SO_REUSEPORT, true);
                ChannelFuture[] futures = new ChannelFuture[threads];
                for (int i = 0; i < threads; i++) {
                    futures[i] = b.bind("0.0.0.0", port).sync();
                }
                System.out.println("Netty (epoll reuseport x" + threads + ") listening on 0.0.0.0:" + port);
                futures[0].channel().closeFuture().sync();
            } else {
                ChannelFuture f = b.bind("0.0.0.0", port).sync();
                System.out.println("Netty (nio) listening on 0.0.0.0:" + port);
                f.channel().closeFuture().sync();
            }
        } finally {
            group.shutdownGracefully();
        }
    }

    @ChannelHandler.Sharable
    private static final class BenchHandler extends SimpleChannelInboundHandler<FullHttpRequest> {
        @Override
        protected void channelRead0(ChannelHandlerContext ctx, FullHttpRequest req) throws Exception {
            boolean keepAlive = HttpUtil.isKeepAlive(req);
            String uri = req.uri();
            int qIdx = uri.indexOf('?');
            String path = qIdx >= 0 ? uri.substring(0, qIdx) : uri;
            HttpMethod method = req.method();

            HttpResponseStatus status = HttpResponseStatus.OK;
            AsciiString contentType = CONTENT_TYPE_JSON;
            byte[] body;

            if (method == HttpMethod.GET && "/plaintext".equals(path)) {
                contentType = CONTENT_TYPE_TEXT;
                body = HELLO_BYTES;
            } else if (method == HttpMethod.GET && "/health".equals(path)) {
                contentType = CONTENT_TYPE_TEXT;
                body = OK_BYTES;
            } else if (method == HttpMethod.GET && "/json".equals(path)) {
                Map<String, Object> obj = new LinkedHashMap<>(4);
                obj.put("message", "Hello, World!");
                obj.put("server", "netty");
                obj.put("ok", Boolean.TRUE);
                obj.put("status", 200);
                body = MAPPER.writeValueAsBytes(obj);
            } else if (method == HttpMethod.GET && path.startsWith("/users/") && path.indexOf('/', 7) < 0) {
                String uid = path.substring(7);
                String fields = "id,name,role";
                if (qIdx >= 0) {
                    QueryStringDecoder qd = new QueryStringDecoder(uri);
                    List<String> fv = qd.parameters().get("fields");
                    if (fv != null && !fv.isEmpty() && !fv.get(0).isEmpty()) {
                        fields = fv.get(0);
                    }
                }
                Map<String, Object> obj = new LinkedHashMap<>(4);
                obj.put("id", uid);
                obj.put("name", "user_" + uid);
                obj.put("role", "member");
                obj.put("fields", fields);
                body = MAPPER.writeValueAsBytes(obj);
            } else if (method == HttpMethod.POST && "/echo-json".equals(path)) {
                try {
                    byte[] raw = new byte[req.content().readableBytes()];
                    req.content().getBytes(req.content().readerIndex(), raw);
                    JsonNode node = MAPPER.readTree(raw);
                    if (node == null || !node.isObject() || !node.has("user") || !node.has("score")) {
                        status = HttpResponseStatus.BAD_REQUEST;
                        body = MAPPER.writeValueAsBytes(Map.of("ok", false, "error", "missing user or score"));
                    } else {
                        String user = node.get("user").asText();
                        long score = node.get("score").asLong();
                        int tagCount = node.has("tags") && node.get("tags").isArray() ? node.get("tags").size() : 0;
                        Map<String, Object> obj = new LinkedHashMap<>(4);
                        obj.put("echo_user", user);
                        obj.put("doubled", score * 2L);
                        obj.put("tag_count", tagCount);
                        obj.put("ok", Boolean.TRUE);
                        body = MAPPER.writeValueAsBytes(obj);
                    }
                } catch (Exception e) {
                    status = HttpResponseStatus.BAD_REQUEST;
                    body = MAPPER.writeValueAsBytes(Map.of("ok", false, "error", "invalid JSON body"));
                }
            } else if (method == HttpMethod.GET && "/compute".equals(path)) {
                int n = 28;
                if (qIdx >= 0) {
                    QueryStringDecoder qd = new QueryStringDecoder(uri);
                    List<String> nv = qd.parameters().get("n");
                    if (nv != null && !nv.isEmpty()) {
                        try { n = Integer.parseInt(nv.get(0)); } catch (NumberFormatException ignored) {}
                    }
                }
                if (n < 0) n = 0;
                if (n > 34) n = 34;
                long val = fib(n);
                Map<String, Object> obj = new LinkedHashMap<>(3);
                obj.put("n", n);
                obj.put("fib", val);
                obj.put("ok", Boolean.TRUE);
                body = MAPPER.writeValueAsBytes(obj);
            } else {
                status = HttpResponseStatus.NOT_FOUND;
                contentType = CONTENT_TYPE_TEXT;
                body = ("404 Not Found: " + path).getBytes(StandardCharsets.UTF_8);
            }

            ByteBuf buf = Unpooled.wrappedBuffer(body);
            FullHttpResponse resp = new DefaultFullHttpResponse(HttpVersion.HTTP_1_1, status, buf, false);
            HttpHeaders h = resp.headers();
            h.set(HttpHeaderNames.CONTENT_TYPE, contentType);
            h.setInt(HttpHeaderNames.CONTENT_LENGTH, body.length);
            h.set(HttpHeaderNames.SERVER, SERVER_NAME);
            h.set(HttpHeaderNames.DATE, cachedDate);
            if (keepAlive) {
                h.set(HttpHeaderNames.CONNECTION, HttpHeaderValues.KEEP_ALIVE);
                ctx.write(resp);
            } else {
                h.set(HttpHeaderNames.CONNECTION, HttpHeaderValues.CLOSE);
                ctx.writeAndFlush(resp).addListener(ChannelFutureListener.CLOSE);
            }
        }

        @Override
        public void channelReadComplete(ChannelHandlerContext ctx) {
            ctx.flush();
        }

        @Override
        public void exceptionCaught(ChannelHandlerContext ctx, Throwable cause) {
            ctx.close();
        }
    }
}
