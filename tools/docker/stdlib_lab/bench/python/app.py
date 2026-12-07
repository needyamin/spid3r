import gzip
import json
from urllib.parse import parse_qs
from psycopg2.pool import ThreadedConnectionPool

pool = ThreadedConnectionPool(
    4,
    16,
    host="postgres",
    port=5432,
    user="spid3r",
    password="spid3r_pass",
    dbname="spid3r",
)


async def app(scope, receive, send):
    if scope["type"] != "http":
        return
    path = scope.get("path", "/")
    if path == "/health":
        await send({
            "type": "http.response.start",
            "status": 200,
            "headers": [(b"content-type", b"text/plain"), (b"content-length", b"2")],
        })
        await send({"type": "http.response.body", "body": b"ok"})
        return

    if path == "/item":
        qs = parse_qs(scope.get("query_string", b"").decode("utf-8", "replace"))
        name = qs.get("name", ["precision-check"])[0] or "precision-check"
        conn = pool.getconn()
        try:
            with conn.cursor() as cur:
                cur.execute(
                    "SELECT id, name, amount::text AS amount, active FROM items WHERE name = %s LIMIT 1",
                    (name,),
                )
                row = cur.fetchone()
        finally:
            pool.putconn(conn)

        if row is None:
            body = b'{"error":"not_found"}'
            await send({
                "type": "http.response.start",
                "status": 404,
                "headers": [
                    (b"content-type", b"application/json"),
                    (b"content-length", str(len(body)).encode()),
                ],
            })
            await send({"type": "http.response.body", "body": body})
            return

        payload = json.dumps({
            "id": int(row[0]),
            "name": str(row[1]),
            "amount": str(row[2]),
            "active": bool(row[3]),
            "runtime": "python-uvicorn",
        }).encode("utf-8")
        gz = gzip.compress(payload, compresslevel=6)
        await send({
            "type": "http.response.start",
            "status": 200,
            "headers": [
                (b"content-type", b"application/json"),
                (b"content-encoding", b"gzip"),
                (b"content-length", str(len(gz)).encode()),
            ],
        })
        await send({"type": "http.response.body", "body": gz})
        return

    await send({"type": "http.response.start", "status": 404, "headers": []})
    await send({"type": "http.response.body", "body": b"not found"})
