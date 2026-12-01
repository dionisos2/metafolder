// The frame PDF.js runs in (doc "Decoding media in the web view"), served as
// `/__pdf/frame.js` into `/__pdf/frame.html`: an opaque origin, no token, and
// nothing to fetch but its own code. The page that made it hands it a PDF's
// bytes and asks for pages; it hands back pictures. That is all a flaw in
// PDF.js can reach.
//
// Messages, from the parent only:
//   {id, op: 'open', bytes}             → {id, doc, pages}
//   {id, op: 'page', doc, page, width}  → {id, png}   the page `width` px wide
//   {id, op: 'page', doc, page, scale}  → {id, png}   or at `scale` × 72 dpi
//   {op: 'close', doc}                   (no answer)
// A failure answers {id, error}. Once loaded, the frame says {ready: true}.

// PDF.js, served beside this file (`/__pdf/pdf.mjs`); typed by `pdf.d.mts`.
import * as pdfjs from './pdf.mjs';

/** The most pixels a page is drawn with: an A4 page at 600 dpi is ~35 Mpx. */
const MAX_PIXELS = 40_000_000;

// PDF.js parses in a worker, off this frame's thread. A worker must be of the
// frame's own origin, and an opaque origin has no URL of its own but `blob:`.
const workerCode = await (await fetch('./worker.mjs')).blob();
pdfjs.GlobalWorkerOptions.workerPort = new Worker(
  URL.createObjectURL(new Blob([workerCode], { type: 'text/javascript' })),
  { type: 'module' },
);

/** @type {Map<number, any>} the documents open, by the number handed out */
const documents = new Map();
let nextDoc = 1;

/** @param {any} message @param {Transferable[]} [transfer] */
function answer(message, transfer = []) {
  // The parent's origin is the shell's, which differs per platform; what is
  // sent is a picture of a page it handed in.
  parent.postMessage(message, '*', transfer);
}

/** @param {any} request */
async function handle(request) {
  if (request.op === 'open') {
    const doc = await pdfjs.getDocument({
      data: request.bytes,
      // Nothing is fetched: no font, character map or decoder from outside.
      disableAutoFetch: true,
      disableStream: true,
      useSystemFonts: true,
    }).promise;
    const id = nextDoc++;
    documents.set(id, doc);
    return { doc: id, pages: doc.numPages };
  }
  if (request.op === 'page') {
    const doc = documents.get(request.doc);
    if (!doc) throw new Error('no such document');
    const page = await doc.getPage(request.page);
    const unit = page.getViewport({ scale: 1 });
    let scale = request.width ? request.width / unit.width : request.scale;
    if (!(scale > 0)) throw new Error('no size asked');
    const pixels = unit.width * unit.height * scale * scale;
    if (pixels > MAX_PIXELS) scale *= Math.sqrt(MAX_PIXELS / pixels);
    const viewport = page.getViewport({ scale });
    const canvas = new OffscreenCanvas(Math.ceil(viewport.width), Math.ceil(viewport.height));
    await page.render({ canvas, viewport }).promise;
    page.cleanup();
    return { png: await canvas.convertToBlob({ type: 'image/png' }) };
  }
  if (request.op === 'close') {
    const doc = documents.get(request.doc);
    documents.delete(request.doc);
    await doc?.destroy();
    return null;
  }
  throw new Error(`unknown request ${String(request.op)}`);
}

addEventListener('message', (event) => {
  if (event.source !== parent || typeof event.data !== 'object' || event.data === null) return;
  const request = event.data;
  handle(request).then(
    (result) => {
      if (result !== null) answer({ id: request.id, ...result });
    },
    (error) => answer({ id: request.id, error: String(error?.message ?? error) }),
  );
});

answer({ ready: true });
