const http = require('http');
const zlib = require('zlib');
const { Pool } = require('pg');

const pool = new Pool({
  host: 'postgres',
  port: 5432,
  user: 'spid3r',
  password: 'spid3r_pass',
  database: 'spid3r',
  max: 16,
});

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://localhost');
  if (url.pathname === '/health') {
    res.writeHead(200, { 'Content-Type': 'text/plain', 'Content-Length': 2 });
    res.end('ok');
    return;
  }
  if (url.pathname === '/item') {
    try {
      const name = url.searchParams.get('name') || 'precision-check';
      const r = await pool.query(
        'SELECT id, name, amount::text AS amount, active FROM items WHERE name = $1 LIMIT 1',
        [name]
      );
      if (r.rows.length === 0) {
        const err = Buffer.from(JSON.stringify({ error: 'not_found' }));
        res.writeHead(404, { 'Content-Type': 'application/json', 'Content-Length': err.length });
        res.end(err);
        return;
      }
      const row = r.rows[0];
      const payload = JSON.stringify({
        id: row.id,
        name: row.name,
        amount: row.amount,
        active: row.active,
        runtime: 'nodejs',
      });
      const gz = zlib.gzipSync(payload);
      res.writeHead(200, {
        'Content-Type': 'application/json',
        'Content-Encoding': 'gzip',
        'Content-Length': gz.length,
      });
      res.end(gz);
    } catch (e) {
      const err = Buffer.from(JSON.stringify({ error: String(e) }));
      res.writeHead(500, { 'Content-Type': 'application/json', 'Content-Length': err.length });
      res.end(err);
    }
    return;
  }
  res.writeHead(404);
  res.end('not found');
});

server.keepAliveTimeout = 30000;
server.listen(8080, '0.0.0.0');
