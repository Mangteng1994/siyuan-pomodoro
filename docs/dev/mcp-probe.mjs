// 一次性排查脚本：连本机内核 /mcp，打印 tools/list 里注册了哪些工具
// 用法：node docs/dev/mcp-probe.mjs [port] [apiToken]
const port = process.argv[2] || '6806';
const token = process.argv[3] || '';
const base = `http://127.0.0.1:${port}/mcp`;

const headers = {
  'Content-Type': 'application/json',
  Accept: 'application/json, text/event-stream',
};
if (token) headers.Authorization = `Token ${token}`;

function parse(text) {
  text = text.trim();
  if (!text) return null;
  const data = text
    .split(/\r?\n/)
    .find((l) => l.startsWith('data:'))
    ?.slice(5)
    .trim();
  return JSON.parse(data ?? text);
}

const init = await fetch(base, {
  method: 'POST',
  headers,
  body: JSON.stringify({
    jsonrpc: '2.0',
    id: 1,
    method: 'initialize',
    params: {
      protocolVersion: '2025-03-26',
      capabilities: {},
      clientInfo: { name: 'probe', version: '0.0.1' },
    },
  }),
});
const sid = init.headers.get('mcp-session-id');
console.log('initialize status:', init.status, 'session:', sid);
console.log('initialize body:', JSON.stringify(parse(await init.text())?.result?.serverInfo ?? null));
if (!sid) process.exit(1);

await fetch(base, {
  method: 'POST',
  headers: { ...headers, 'Mcp-Session-Id': sid },
  body: JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }),
});

const list = await fetch(base, {
  method: 'POST',
  headers: { ...headers, 'Mcp-Session-Id': sid },
  body: JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'tools/list' }),
});
const body = parse(await list.text());
const tools = body?.result?.tools ?? [];
console.log('tools/list status:', list.status, '工具数:', tools.length);
for (const t of tools) console.log(' -', t.name);
if (body?.error) console.log('error:', JSON.stringify(body.error));

await fetch(base, { method: 'DELETE', headers: { ...headers, 'Mcp-Session-Id': sid } });
process.exit(0);
