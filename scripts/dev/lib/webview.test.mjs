// scripts/dev/lib/webview.mjs over the DevTools protocol (the Windows driver
// of scripts/dev/lib/gui-driver.sh), against a fake DevTools endpoint: the
// page found in /json/list, a DevTools window skipped, expressions evaluated,
// keys and the mouse sent as input events, and the exit statuses. The WebKit
// protocol is exercised by gui-e2e.sh itself on Linux.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { createHash } from 'node:crypto';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { keyEvents } from './cdp-keys.mjs';

const script = fileURLToPath(new URL('./webview.mjs', import.meta.url));

/** A DevTools endpoint: one page, answering Runtime.evaluate with `value`. */
async function fakeDevTools(value) {
  const received = [];
  const server = createServer((req, res) => {
    const { port } = server.address();
    res.setHeader('content-type', 'application/json');
    res.end(
      JSON.stringify([
        { type: 'page', url: 'devtools://devtools/inspector.html', webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/page/0` },
        { type: 'page', url: 'http://127.0.0.1:7524/', webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/page/1` },
      ]),
    );
  });
  server.on('upgrade', (req, socket) => {
    const accept = createHash('sha1')
      .update(`${req.headers['sec-websocket-key']}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
      .digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    const page = req.url;
    let buffer = Buffer.alloc(0);
    socket.on('data', (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      // Client frames: masked text, short or 16-bit lengths.
      while (buffer.length >= 6) {
        let length = buffer[1] & 0x7f;
        let offset = 2;
        if (length === 126) {
          length = buffer.readUInt16BE(2);
          offset = 4;
        }
        if (buffer.length < offset + 4 + length) return;
        const mask = buffer.subarray(offset, offset + 4);
        const payload = Buffer.from(buffer.subarray(offset + 4, offset + 4 + length).map((b, i) => b ^ mask[i % 4]));
        const opcode = buffer[0] & 0x0f;
        buffer = buffer.subarray(offset + 4 + length);
        if (opcode !== 1) continue;
        const message = JSON.parse(payload.toString());
        received.push({ page, ...message });
        const result = message.method === 'Runtime.evaluate' ? { result: { type: 'string', value } } : {};
        const reply = Buffer.from(JSON.stringify({ id: message.id, result }));
        const header = reply.length < 126 ? Buffer.from([0x81, reply.length]) : Buffer.from([0x81, 126, reply.length >> 8, reply.length & 0xff]);
        socket.write(Buffer.concat([header, reply]));
      }
    });
  });
  await new Promise((ready) => server.listen(0, '127.0.0.1', ready));
  return { address: `127.0.0.1:${server.address().port}`, received, close: () => server.close() };
}

/** Runs webview.mjs; resolves with its exit status and outputs. */
function webview(...args) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [script, ...args]);
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => (stdout += d));
    child.stderr.on('data', (d) => (stderr += d));
    child.on('close', (code) => resolve({ code, stdout, stderr }));
  });
}

test('the page is read through the GUI page, not a DevTools window', async () => {
  const devtools = await fakeDevTools('hello');
  const { code, stdout } = await webview('--protocol', 'cdp', devtools.address, 'text', '#status');
  devtools.close();
  assert.equal(code, 0);
  assert.equal(stdout, 'hello\n');
  assert.equal(devtools.received.length, 1);
  assert.equal(devtools.received[0].page, '/devtools/page/1');
  assert.equal(devtools.received[0].method, 'Runtime.evaluate');
  assert.match(devtools.received[0].params.expression, /"#status"/);
  assert.equal(devtools.received[0].params.returnByValue, true);
});

test('keys are dispatched as key events, in order', async () => {
  const devtools = await fakeDevTools('');
  const { code } = await webview('--protocol', 'cdp', devtools.address, 'key', 'colon', 'ctrl+p');
  devtools.close();
  assert.equal(code, 0);
  assert.deepEqual(
    devtools.received.map((m) => [m.method, m.params]),
    [...keyEvents('colon'), ...keyEvents('ctrl+p')].map((e) => ['Input.dispatchKeyEvent', e]),
  );
});

test('text is typed a key per character', async () => {
  const devtools = await fakeDevTools('');
  const { code } = await webview('--protocol', 'cdp', devtools.address, 'type', 'ab');
  devtools.close();
  assert.equal(code, 0);
  assert.deepEqual(
    devtools.received.filter((m) => m.params.type === 'keyDown').map((m) => m.params.text),
    ['a', 'b'],
  );
});

test('a drag presses the left button at one point and releases it at the other', async () => {
  const devtools = await fakeDevTools('');
  const { code } = await webview('--protocol', 'cdp', devtools.address, 'drag', '10', '20', '210', '20');
  devtools.close();
  assert.equal(code, 0);
  assert.deepEqual(
    devtools.received.map((m) => [m.method, m.params.type, m.params.x, m.params.y]),
    [
      ['Input.dispatchMouseEvent', 'mouseMoved', 10, 20],
      ['Input.dispatchMouseEvent', 'mousePressed', 10, 20],
      ['Input.dispatchMouseEvent', 'mouseMoved', 210, 20],
      ['Input.dispatchMouseEvent', 'mouseReleased', 210, 20],
    ],
  );
  assert.equal(devtools.received[1].params.button, 'left');
});

test('a right click presses and releases the right button in place', async () => {
  const devtools = await fakeDevTools('');
  const { code } = await webview('--protocol', 'cdp', devtools.address, 'right-click', '5', '6');
  devtools.close();
  assert.equal(code, 0);
  assert.deepEqual(
    devtools.received.filter((m) => m.params.type !== 'mouseMoved').map((m) => [m.params.type, m.params.button, m.params.x, m.params.y]),
    [
      ['mousePressed', 'right', 5, 6],
      ['mouseReleased', 'right', 5, 6],
    ],
  );
});

test('nothing listening is exit 2', async () => {
  const devtools = await fakeDevTools('');
  devtools.close();
  const { code, stderr } = await webview('--protocol', 'cdp', devtools.address, 'ready');
  assert.equal(code, 2);
  assert.match(stderr, /no DevTools port/);
});

test('keys are refused over the WebKit protocol: xdotool presses them on Linux', async () => {
  const { code, stderr } = await webview('--protocol', 'webkit', '127.0.0.1:1', 'key', 'Return');
  assert.equal(code, 2);
  assert.match(stderr, /cdp protocol/);
});
