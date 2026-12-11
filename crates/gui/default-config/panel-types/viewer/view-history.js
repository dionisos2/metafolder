// The viewer's back and forward (doc "viewer panel"): a browser's history of
// the views the panel has shown — a file or a folder, whether it followed the
// selection or was walked to, or a node of a tree with the walk below it — and
// the panel state that shows one of them again.
//
// A view is recorded when it is shown, not when the selection moves: a hidden
// viewer that the selection crosses many times records only what it ends up
// showing.

import { samePath } from '/__ui.js';

/** A path, exact (doc "Tree names").
 *  @typedef {Metafolder.WirePath} Path */
/** @typedef {{uuid: string, repo: string}} NodeRef */
/** @typedef {{uuid: string, name: string}} TrailStep */
/**
 * @typedef {{kind: 'path', path: Path}
 *   | {kind: 'node', node: NodeRef, trail: TrailStep[]}} View
 */

/** @param {View} a @param {View} b */
export function sameView(a, b) {
  if (a.kind === 'path' || b.kind === 'path') {
    return a.kind === 'path' && b.kind === 'path' && samePath(a.path, b.path);
  }
  return (
    a.node.uuid === b.node.uuid &&
    a.node.repo === b.node.repo &&
    a.trail.length === b.trail.length &&
    a.trail.every((step, i) => step.uuid === b.trail[i]?.uuid)
  );
}

/**
 * @param {{limit: number}} options how many views to keep, the oldest dropped
 */
export function createViewHistory({ limit }) {
  /** @type {View[]} */
  let views = [];
  let index = -1;

  return {
    /** The panel shows `view`: a step, unless it is the view shown already.
     *  Going somewhere new after going back drops the views ahead.
     *  @param {View} view */
    visit(view) {
      const current = views[index];
      if (current !== undefined && sameView(current, view)) return;
      views = [...views.slice(0, index + 1), view].slice(-limit);
      index = views.length - 1;
    },
    /** The view before, or null: the caller shows it. @returns {View|null} */
    back() {
      if (index <= 0) return null;
      index -= 1;
      return views[index] ?? null;
    },
    /** The view after, once gone back, or null. @returns {View|null} */
    forward() {
      if (index >= views.length - 1) return null;
      index += 1;
      return views[index] ?? null;
    },
    /** The newest view, once gone back, or null: the caller shows it.
     *  @returns {View|null} */
    last() {
      if (index >= views.length - 1) return null;
      index = views.length - 1;
      return views[index] ?? null;
    },
    canBack: () => index > 0,
    canForward: () => index < views.length - 1,
  };
}

/**
 * The panel state that shows `view` again, given the selection the panel
 * follows: following it when the view is one of its own — one of its paths,
 * or a node walked below the selected node — else walked to, as a click on a
 * tile is, without changing the selection.
 *
 * @param {View} view
 * @param {{paths: Path[], selected: NodeRef|null}} selection
 * @returns {{localPath: Path|null, localNode: NodeRef|null, activeIndex: number,
 *   nodeTrail: TrailStep[]}}
 */
export function restoreView(view, { paths, selected }) {
  if (view.kind === 'path') {
    const at = paths.findIndex((path) => samePath(path, view.path));
    return {
      localPath: at === -1 ? view.path : null,
      localNode: null,
      activeIndex: Math.max(at, 0),
      nodeTrail: [],
    };
  }
  const followed =
    paths.length === 0 &&
    selected !== null &&
    selected.uuid === view.node.uuid &&
    selected.repo === view.node.repo;
  return {
    localPath: null,
    localNode: followed ? null : view.node,
    activeIndex: 0,
    nodeTrail: view.trail,
  };
}
