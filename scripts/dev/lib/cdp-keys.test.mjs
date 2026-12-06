// The keys the Windows driver presses (scripts/dev/lib/cdp-keys.mjs): the
// xdotool names the scenarios use, as the DevTools protocol's key events. The
// GUI's matcher reads `key` and the modifier flags, and a field the `text`.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { keyEvents, textEvents } from './cdp-keys.mjs';

const CTRL = 2;
const SHIFT = 8;
const ALT = 1;

const down = (name) => keyEvents(name)[0];

test('a key is pressed then released', () => {
  const [press, release] = keyEvents('Return');
  assert.equal(keyEvents('Return').length, 2);
  assert.deepEqual(
    { type: press.type, key: press.key, code: press.code, vk: press.windowsVirtualKeyCode, text: press.text },
    { type: 'keyDown', key: 'Enter', code: 'Enter', vk: 13, text: '\r' },
  );
  assert.deepEqual({ type: release.type, key: release.key, code: release.code }, { type: 'keyUp', key: 'Enter', code: 'Enter' });
});

test('a letter types itself', () => {
  assert.deepEqual(
    { type: down('k').type, key: down('k').key, code: down('k').code, text: down('k').text, modifiers: down('k').modifiers },
    { type: 'keyDown', key: 'k', code: 'KeyK', text: 'k', modifiers: 0 },
  );
  assert.equal(down('0').code, 'Digit0');
  assert.equal(down('0').windowsVirtualKeyCode, 48);
});

test('a control chord types nothing and carries its modifiers', () => {
  const p = down('ctrl+p');
  assert.equal(p.type, 'rawKeyDown');
  assert.equal(p.key, 'p');
  assert.equal(p.code, 'KeyP');
  assert.equal(p.windowsVirtualKeyCode, 80);
  assert.equal(p.modifiers, CTRL);
  assert.equal(p.text, undefined);
  assert.equal(down('ctrl+alt+y').modifiers, CTRL | ALT);
  assert.equal(down('alt+Down').modifiers, ALT);
  assert.equal(down('alt+Down').key, 'ArrowDown');
});

test('shift makes a letter capital', () => {
  const e = down('shift+e');
  assert.deepEqual({ key: e.key, code: e.code, text: e.text, modifiers: e.modifiers }, { key: 'E', code: 'KeyE', text: 'E', modifiers: SHIFT });
});

test('punctuation by its xdotool name, shifted where a US keyboard shifts it', () => {
  assert.deepEqual([down('colon').key, down('colon').code, down('colon').modifiers, down('colon').text], [':', 'Semicolon', SHIFT, ':']);
  assert.deepEqual([down('plus').key, down('plus').code, down('plus').modifiers], ['+', 'Equal', SHIFT]);
  assert.deepEqual([down('minus').key, down('minus').code, down('minus').modifiers], ['-', 'Minus', 0]);
});

test('every named key the scenarios press', () => {
  const named = {
    Escape: ['Escape', 27], BackSpace: ['Backspace', 8], Tab: ['Tab', 9], Home: ['Home', 36],
    Left: ['ArrowLeft', 37], Up: ['ArrowUp', 38], Right: ['ArrowRight', 39], Down: ['ArrowDown', 40],
    F3: ['F3', 114], Delete: ['Delete', 46], End: ['End', 35],
  };
  for (const [name, [key, vk]] of Object.entries(named)) {
    const e = down(name);
    assert.deepEqual([e.key, e.windowsVirtualKeyCode, e.type], [key, vk, 'rawKeyDown'], name);
  }
  assert.equal(down('shift+Tab').modifiers, SHIFT);
  assert.equal(down('shift+Return').modifiers, SHIFT);
});

test('an unknown key is an error, not a key silently dropped', () => {
  assert.throws(() => keyEvents('Hyper_L'), /unknown key/);
  assert.throws(() => keyEvents('banana+k'), /unknown modifier/);
});

test('text is typed a character at a time, any character', () => {
  const events = textEvents('a B—');
  assert.deepEqual(
    events.filter((e) => e.type === 'keyDown').map((e) => e.text),
    ['a', ' ', 'B', '—'],
  );
  assert.equal(events.length, 8, 'each pressed and released');
});
