// Manual browser experiment for Spiral #3398. Run with Node.js 20+.
import { createServer } from 'node:http';

const frames = [
  'id: 8\ndata: B\n',
  'id: 8\n\n',
  'id: 8\ndata: B\n\n',
  'id: 8',
  'id: 8\n',
  'id:\n\n',
  'id\n\n',
  'id:\ndata: B\n\n',
  ': ping\n\n',
  'id: 8\ndata:\n\n',
];

function experiment() {
  const output = document.querySelector('tbody');
  const buttons = document.querySelectorAll('button');

  function observe(index) {
    return new Promise(resolve => {
      const ids = [];
      const stream = new EventSource('/sample/' + index + '/' + crypto.randomUUID());
      const finish = header => {
        clearTimeout(deadline);
        stream.close();
        resolve([JSON.stringify(frames[index]), JSON.stringify(ids), header]);
      };
      const deadline = setTimeout(() => finish('inconclusive'), 8000);
      stream.onmessage = e => ids.push(e.lastEventId);
      stream.addEventListener('request', e => finish(JSON.parse(e.data) ?? 'absent'));
    });
  }

  for (const button of buttons) {
    button.onclick = async () => {
      buttons.forEach(b => b.disabled = true);
      output.replaceChildren();
      try {
        for (let i = 0; i < Number(button.value); i++) {
          const cells = await observe(i);
          const row = output.insertRow();
          for (const cell of cells) row.insertCell().textContent = cell;
        }
      } finally {
        buttons.forEach(b => b.disabled = false);
      }
    };
  }
}

const page = `<!doctype html><meta charset="utf-8"><title>Spiral SSE reconnect check</title>
<h1>Which ID comes back?</h1>
<p>Each connection starts with message 7. The last row of the full run is an empty-data control.</p>
<button value="3">Run first three</button> <button value="10">Run nine cases and control</button>
<table><thead><tr><th>Trailing frame</th><th>Listener IDs</th><th>Last-Event-ID</th></tr></thead><tbody></tbody></table>
<script>const frames = ${JSON.stringify(frames)}; (${experiment.toString()})();</script>`;

const pending = new Map();
const server = createServer((req, res) => {
  res.setHeader('Cache-Control', 'no-store');
  const stop = status => res.writeHead(status).end();
  if (req.headers.host !== authority || req.method !== 'GET') return stop(403);
  if (req.url === '/') {
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    return res.end(page);
  }
  const match = /^\/sample\/(\d)\/[0-9a-f-]{36}$/.exec(req.url);
  if (!match) return stop(404);

  const key = req.url;
  const send = body => res.writeHead(200, { 'Content-Type': 'text/event-stream' }).end(body);
  if (pending.has(key)) {
    clearTimeout(pending.get(key));
    pending.delete(key);
    const id = req.headers['last-event-id'] ?? null;
    return send('event: request\ndata: ' + JSON.stringify(id) + '\n\n');
  }
  if (pending.size >= 128) return stop(204);
  pending.set(key, setTimeout(() => pending.delete(key), 30_000).unref());
  send('retry: 100\nid: 7\ndata: A\n\n' + frames[Number(match[1])]);
});

let authority;
server.listen(0, '127.0.0.1', () => {
  authority = '127.0.0.1:' + server.address().port;
  console.log('http://' + authority + '/');
});
