// Keys as the DevTools protocol presses them (Input.dispatchKeyEvent), for the
// Windows driver of scripts/dev/lib/gui-driver.sh: the scenarios name keys as
// xdotool does (colon, Return, ctrl+p, shift+Tab), and on Linux xdotool presses
// them on a US keymap; here the same names become the events a US keyboard
// would give the page. A key that types (a letter, `:`, Return) is a keyDown
// carrying its text; one that does not, or a chord with ctrl or alt, a
// rawKeyDown. An unknown name throws: a key silently dropped would pass for a
// key the GUI ignored.

/** The protocol's modifier bits. */
const MODIFIERS = { alt: 1, ctrl: 2, control: 2, super: 4, meta: 4, shift: 8 };

/** xdotool name → [key, code, Windows virtual key code, text]. */
const NAMED = {
  Return: ['Enter', 'Enter', 13, '\r'],
  Escape: ['Escape', 'Escape', 27],
  BackSpace: ['Backspace', 'Backspace', 8],
  Tab: ['Tab', 'Tab', 9],
  Delete: ['Delete', 'Delete', 46],
  Home: ['Home', 'Home', 36],
  End: ['End', 'End', 35],
  Prior: ['PageUp', 'PageUp', 33],
  Next: ['PageDown', 'PageDown', 34],
  Left: ['ArrowLeft', 'ArrowLeft', 37],
  Up: ['ArrowUp', 'ArrowUp', 38],
  Right: ['ArrowRight', 'ArrowRight', 39],
  Down: ['ArrowDown', 'ArrowDown', 40],
  space: [' ', 'Space', 32, ' '],
};
for (let n = 1; n <= 12; n++) NAMED[`F${n}`] = [`F${n}`, `F${n}`, 111 + n];

/** A US keyboard's punctuation: xdotool name → [character, code, virtual key, shifted]. */
const PUNCTUATION = {
  colon: [':', 'Semicolon', 186, true],
  semicolon: [';', 'Semicolon', 186, false],
  plus: ['+', 'Equal', 187, true],
  equal: ['=', 'Equal', 187, false],
  minus: ['-', 'Minus', 189, false],
  underscore: ['_', 'Minus', 189, true],
  comma: [',', 'Comma', 188, false],
  period: ['.', 'Period', 190, false],
  slash: ['/', 'Slash', 191, false],
  question: ['?', 'Slash', 191, true],
  exclam: ['!', 'Digit1', 49, true],
  at: ['@', 'Digit2', 50, true],
  numbersign: ['#', 'Digit3', 51, true],
  dollar: ['$', 'Digit4', 52, true],
  backslash: ['\\', 'Backslash', 220, false],
  bracketleft: ['[', 'BracketLeft', 219, false],
  bracketright: [']', 'BracketRight', 221, false],
  apostrophe: ["'", 'Quote', 222, false],
  quotedbl: ['"', 'Quote', 222, true],
  grave: ['`', 'Backquote', 192, false],
  asciitilde: ['~', 'Backquote', 192, true],
};

/** [key, code, virtual key, text] for a key name, before modifiers. */
function base(name, shift) {
  if (NAMED[name]) return NAMED[name];
  if (/^[a-zA-Z]$/.test(name)) {
    const upper = name.toUpperCase();
    const key = shift ? upper : name;
    return [key, `Key${upper}`, upper.charCodeAt(0), key];
  }
  if (/^[0-9]$/.test(name)) return [name, `Digit${name}`, name.charCodeAt(0), name];
  const punct = PUNCTUATION[name];
  if (punct) return [punct[0], punct[1], punct[2], punct[0]];
  throw new Error(`unknown key ${name}`);
}

/**
 * The events that press and release `name` (`ctrl+p`, `colon`, `shift+Tab`).
 * @param {string} name
 */
export function keyEvents(name) {
  const parts = name.split('+');
  const keyName = parts.pop();
  let modifiers = 0;
  for (const m of parts) {
    const bit = MODIFIERS[m.toLowerCase()];
    if (bit === undefined) throw new Error(`unknown modifier ${m} in ${name}`);
    modifiers |= bit;
  }
  const shift = (modifiers & MODIFIERS.shift) !== 0;
  if (PUNCTUATION[keyName]?.[3]) modifiers |= MODIFIERS.shift;
  const [key, code, windowsVirtualKeyCode, text] = base(keyName, shift);
  // A chord with ctrl, alt or the logo key types nothing.
  const types = text !== undefined && (modifiers & ~MODIFIERS.shift) === 0;
  const common = { key, code, windowsVirtualKeyCode, nativeVirtualKeyCode: windowsVirtualKeyCode, modifiers };
  return [
    types ? { type: 'keyDown', ...common, text, unmodifiedText: text } : { type: 'rawKeyDown', ...common },
    { type: 'keyUp', ...common },
  ];
}

/**
 * The events that type `text`, a character at a time: each a key carrying
 * its character, whatever the keyboard would need to type it.
 * @param {string} text
 */
export function textEvents(text) {
  return [...text].flatMap((character) => [
    { type: 'keyDown', key: character, text: character, unmodifiedText: character },
    { type: 'keyUp', key: character },
  ]);
}
