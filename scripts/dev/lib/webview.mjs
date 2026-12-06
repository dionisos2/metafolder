// Reaches into the GUI's WebView through WebKit's remote inspector, for
// scripts/dev/gui-e2e.sh (doc "Testing the GUI end to end"): what only a mouse
// reaches is clicked by selector, never by coordinates, so a change of style
// cannot move a click.
//
// Two protocols, one per driver of scripts/dev/lib/gui-driver.sh:
//
// - webkit (Linux): the GUI runs with WEBKIT_INSPECTOR_HTTP_SERVER=<host:port>;
//   its page is the inspector's first target (/socket/1/1/WebPage), whose
//   protocol is multiplexed: a command for the page goes through
//   Target.sendMessageToTarget.
// - cdp (Windows): WebView2 runs with --remote-debugging-port=<port>; the page
//   is the "page" target /json/list names, spoken to directly. It also
//   presses keys and moves the mouse, as input events dispatched to the page
//   (Input.dispatchKeyEvent, Input.dispatchMouseEvent): on Linux xdotool does.
//
// Usage: node webview.mjs [--protocol webkit|cdp] <host:port> <action> <args…>
//   ready                                 the page answers
//   click <selector> [<text> [<inner selector> [<inner text>]]]
//       clicks the one visible element matching <selector> whose text
//       contains <text> — or, with <inner selector>, the one visible element
//       inside it matching that (and containing <inner text>). Selectors are
//       matched in the document and in every shadow root (the panels').
//   contextmenu <selector> [<text> [<inner selector> [<inner text>]]]
//       right-clicks the middle of that element (the event, not the mouse:
//       the selection is left as it is)
//   bounds <selector> [<text> [<inner selector> [<inner text>]]]
//       prints that element's left, top, right and bottom, in the page's
//       coordinates
//   text <selector> [<text> [<inner selector> [<inner text>]]]
//       prints that element's text (an input's: its value)
//   zoom <selector> [<text> [<inner selector> [<inner text>]]]
//       prints the CSS zoom of the panel body holding that element
//   scroll <selector> [<text> [<inner selector> [<inner text>]]]
//       prints how far that element is scrolled down (its scrollTop, rounded)
//   watch-size <selector> [<text> [<inner selector> [<inner text>]]]
//       starts recording every height that element takes (a ResizeObserver),
//       from the one it has now
//   sizes <selector> [<text> [<inner selector> [<inner text>]]]
//       prints the heights recorded since watch-size, in order, one per change
//   focused <selector> [<text> [<inner selector> [<inner text>]]]
//       succeeds when that element holds the keyboard focus
//   no-field
//       succeeds when no text field holds the keyboard focus, so a letter pressed
//       now is a binding
// cdp only:
//   key <key…>              presses keys, named as xdotool names them (colon,
//                           Return, ctrl+p, shift+Tab, alt+Down)
//   type <text>             types the text, a key per character
//   drag <x1> <y1> <x2> <y2>  the left button down at one point, up at the other
//   right-click <x> <y>     the right button clicked at that point
// Exit status: 0 done, 1 not exactly one element matches (nothing clicked),
// 2 no page or a protocol error.

import { keyEvents, textEvents } from './cdp-keys.mjs';

const argv = process.argv.slice(2);
let protocol = 'webkit';
if (argv[0] === '--protocol') {
  protocol = argv[1];
  argv.splice(0, 2);
}
const [address, action, ...args] = argv;
const TIMEOUT_MS = 5000;

// Runs in the page: `args` are this script's, passed as JSON.
function inPage(action, args) {
  const [selector, text, inner, innerText] = args;
  /** @param {ParentNode} root @returns {Element[]} */
  const deep = (root, sel) => {
    const found = [...root.querySelectorAll(sel)];
    for (const e of root.querySelectorAll('*')) if (e.shadowRoot) found.push(...deep(e.shadowRoot, sel));
    return found;
  };
  const visible = (e) => e.getClientRects().length > 0;
  const holds = (e, t) => t === undefined || t === '' || (e.textContent ?? '').includes(t);
  if (action === 'ready') return 'ready';
  let active = document.activeElement;
  while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement;
  if (action === 'no-field') {
    const inField =
      active instanceof HTMLInputElement ||
      active instanceof HTMLTextAreaElement ||
      active instanceof HTMLSelectElement ||
      /** @type {HTMLElement|null} */ (active)?.isContentEditable;
    return inField ? { miss: `the focus is in ${active.tagName}` } : 'no field';
  }
  let hits = deep(document, selector).filter((e) => visible(e) && holds(e, text));
  if (inner !== undefined) {
    hits = hits
      .flatMap((e) => [...e.querySelectorAll(inner)])
      .filter((e) => visible(e) && holds(e, innerText));
  }
  if (hits.length !== 1)
    return {
      miss: `${hits.length} visible elements match ${JSON.stringify(args)}`,
    };
  if (action === 'click') {
    /** @type {HTMLElement} */ (hits[0]).click();
    return 'clicked';
  }
  const hit = hits[0];
  if (action === 'focused') {
    return hit === active ? 'focused' : { miss: `the focus is in ${active?.tagName}` };
  }
  if (action === 'bounds') {
    const rect = hit.getBoundingClientRect();
    return [rect.left, rect.top, rect.right, rect.bottom].map(Math.round).join(' ');
  }
  if (action === 'contextmenu') {
    const rect = hit.getBoundingClientRect();
    hit.dispatchEvent(
      new MouseEvent('contextmenu', {
        bubbles: true,
        composed: true,
        cancelable: true,
        clientX: rect.left + rect.width / 2,
        clientY: rect.top + rect.height / 2,
      }),
    );
    return 'opened';
  }
  if (action === 'zoom') {
    return getComputedStyle(hit.closest('.mf-panel-body') ?? hit).zoom;
  }
  if (action === 'watch-size') {
    const record = [Math.round(hit.getBoundingClientRect().height)];
    hit.__mfSizes = record;
    new ResizeObserver(() => {
      const height = Math.round(hit.getBoundingClientRect().height);
      if (record[record.length - 1] !== height) record.push(height);
    }).observe(hit);
    return 'watching';
  }
  if (action === 'sizes') return (hit.__mfSizes ?? []).join(' ');
  if (action === 'scroll') return Math.round(hit.scrollTop);
  if (hit instanceof HTMLInputElement || hit instanceof HTMLTextAreaElement) return hit.value;
  return (hit.textContent ?? '').trim();
}

function fail(code, message) {
  process.stderr.write(`webview: ${message}\n`);
  process.exit(code);
}

const PAGE_ACTIONS = ['ready', 'no-field', 'click', 'bounds', 'contextmenu', 'text', 'zoom', 'scroll', 'focused', 'watch-size', 'sizes'];
const INPUT_ACTIONS = ['key', 'type', 'drag', 'right-click'];

if (!['webkit', 'cdp'].includes(protocol)) fail(2, `unknown protocol ${protocol}`);
if (![...PAGE_ACTIONS, ...INPUT_ACTIONS].includes(action)) fail(2, `unknown action ${action}`);
if (INPUT_ACTIONS.includes(action) && protocol !== 'cdp')
  fail(2, `${action} is for the cdp protocol (on Linux, xdotool presses keys)`);
if (!['ready', 'no-field'].includes(action) && !args[0]) fail(2, `${action} needs an argument`);

const timer = setTimeout(() => fail(2, `no answer from the page within ${TIMEOUT_MS} ms`), TIMEOUT_MS);

/** Opens the page, resolves with `send(method, params)` → the command's result. */
async function connect() {
  if (protocol === 'cdp') return connectCdp();
  return connectWebkit();
}

function connectWebkit() {
  return new Promise((resolve) => {
    const socket = new WebSocket(`ws://${address}/socket/1/1/WebPage`);
    const pending = new Map();
    let next = 1;
    socket.onerror = () => fail(2, `no inspector at ${address}`);
    socket.onmessage = (event) => {
      const message = JSON.parse(String(event.data));
      if (message.method === 'Target.targetCreated' && message.params.targetInfo.type === 'page') {
        const targetId = message.params.targetInfo.targetId;
        resolve((method, params) => {
          const id = next++;
          socket.send(
            JSON.stringify({
              id,
              method: 'Target.sendMessageToTarget',
              params: { targetId, message: JSON.stringify({ id, method, params }) },
            }),
          );
          return new Promise((done) => pending.set(id, done));
        });
      } else if (message.method === 'Target.dispatchMessageFromTarget') {
        const reply = JSON.parse(message.params.message);
        if (reply.error) fail(2, reply.error.message);
        pending.get(reply.id)?.(reply.result);
      } else if (message.error) {
        fail(2, message.error.message);
      }
    };
  });
}

async function connectCdp() {
  let targets;
  try {
    targets = await (await fetch(`http://${address}/json/list`)).json();
  } catch {
    fail(2, `no DevTools port at ${address}`);
  }
  // The GUI's page, not a DevTools window opened inside it.
  const page = targets.find((t) => t.type === 'page' && !t.url.startsWith('devtools:'));
  if (!page) fail(2, `no page among the DevTools targets at ${address}`);
  const socket = new WebSocket(page.webSocketDebuggerUrl);
  const pending = new Map();
  let next = 1;
  socket.onerror = () => fail(2, `the page at ${address} refused the connection`);
  socket.onmessage = (event) => {
    const reply = JSON.parse(String(event.data));
    if (reply.id === undefined) return;
    if (reply.error) fail(2, reply.error.message);
    pending.get(reply.id)?.(reply.result);
  };
  await new Promise((open) => (socket.onopen = open));
  return (method, params) => {
    const id = next++;
    socket.send(JSON.stringify({ id, method, params }));
    return new Promise((done) => pending.set(id, done));
  };
}

function done(value) {
  clearTimeout(timer);
  process.stdout.write(`${value}\n`);
  process.exit(0);
}

const send = await connect();

if (action === 'key') {
  for (const name of args) for (const event of keyEvents(name)) await send('Input.dispatchKeyEvent', event);
  done('pressed');
} else if (action === 'type') {
  for (const event of textEvents(args[0])) await send('Input.dispatchKeyEvent', event);
  done('typed');
} else if (action === 'drag' || action === 'right-click') {
  const [x1, y1, x2, y2] = args.map(Number);
  const button = action === 'drag' ? 'left' : 'right';
  const mouse = (type, x, y, extra = {}) =>
    send('Input.dispatchMouseEvent', { type, x, y, button, clickCount: 1, ...extra });
  await mouse('mouseMoved', x1, y1, { button: 'none', clickCount: 0 });
  await mouse('mousePressed', x1, y1, { buttons: button === 'left' ? 1 : 2 });
  if (action === 'drag') await mouse('mouseMoved', x2, y2, { buttons: 1 });
  await mouse('mouseReleased', action === 'drag' ? x2 : x1, action === 'drag' ? y2 : y1, { buttons: 0 });
  done(action === 'drag' ? 'dragged' : 'clicked');
} else {
  const expression = `(${inPage.toString()})(${JSON.stringify(action)}, ${JSON.stringify(args)})`;
  const { result, wasThrown, exceptionDetails } = await send('Runtime.evaluate', {
    expression,
    returnByValue: true,
  });
  if (wasThrown || exceptionDetails)
    fail(2, `thrown in the page: ${result.description ?? JSON.stringify(result)}`);
  if (result.value && typeof result.value === 'object' && 'miss' in result.value) fail(1, result.value.miss);
  done(result.value);
}
