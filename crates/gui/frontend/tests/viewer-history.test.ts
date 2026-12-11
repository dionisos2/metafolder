// The viewer's back and forward (doc "viewer panel"): a browser's history of
// what the panel has shown — a file or a folder, followed or walked into, or a
// node of a tree — and the state that shows an entry again.

import { describe, expect, test } from 'vitest';
import {
  createViewHistory,
  restoreView,
  sameView,
} from '../../default-config/panel-types/viewer/view-history.js';

const file = (path: string) => ({ kind: 'path' as const, path });
const node = (uuid: string, trail: string[] = []) => ({
  kind: 'node' as const,
  node: { uuid, repo: 'r' },
  trail: trail.map((name) => ({ uuid: `${uuid}/${name}`, name })),
});

describe('sameView', () => {
  test('a path is the same view as the same path, exact', () => {
    expect(sameView(file('/a'), file('/a'))).toBe(true);
    expect(sameView(file('/a'), file('/b'))).toBe(false);
  });

  test('a node is the same view only with the same walk below it', () => {
    expect(sameView(node('t', ['x']), node('t', ['x']))).toBe(true);
    expect(sameView(node('t', ['x']), node('t'))).toBe(false);
    expect(sameView(node('t'), node('u'))).toBe(false);
    expect(sameView(node('t'), file('/t'))).toBe(false);
  });
});

describe('createViewHistory', () => {
  test('nothing to go back or forward to at first', () => {
    const history = createViewHistory({ limit: 10 });
    expect(history.canBack()).toBe(false);
    expect(history.canForward()).toBe(false);
    expect(history.back()).toBeNull();
    expect(history.forward()).toBeNull();
    history.visit(file('/a'));
    expect(history.canBack()).toBe(false);
  });

  test('back and forward walk the views shown, as a browser does', () => {
    const history = createViewHistory({ limit: 10 });
    history.visit(file('/a'));
    history.visit(file('/b'));
    history.visit(file('/c'));
    expect(history.back()).toEqual(file('/b'));
    expect(history.back()).toEqual(file('/a'));
    expect(history.canBack()).toBe(false);
    expect(history.forward()).toEqual(file('/b'));
    expect(history.forward()).toEqual(file('/c'));
    expect(history.canForward()).toBe(false);
  });

  test('last goes forward to the newest view in one step', () => {
    const history = createViewHistory({ limit: 10 });
    history.visit(file('/a'));
    history.visit(file('/b'));
    history.visit(file('/c'));
    expect(history.last()).toBeNull();
    history.back();
    history.back();
    expect(history.last()).toEqual(file('/c'));
    expect(history.canForward()).toBe(false);
    expect(history.back()).toEqual(file('/b'));
  });

  test('showing the view shown already is not a step', () => {
    const history = createViewHistory({ limit: 10 });
    history.visit(file('/a'));
    history.visit(file('/a'));
    expect(history.canBack()).toBe(false);
  });

  test('a new view after going back drops the views ahead', () => {
    const history = createViewHistory({ limit: 10 });
    history.visit(file('/a'));
    history.visit(file('/b'));
    history.back();
    history.visit(file('/c'));
    expect(history.canForward()).toBe(false);
    expect(history.back()).toEqual(file('/a'));
  });

  test('the view a step lands on, shown again, keeps the views ahead', () => {
    const history = createViewHistory({ limit: 10 });
    history.visit(file('/a'));
    history.visit(file('/b'));
    const target = history.back();
    history.visit(target!);
    expect(history.forward()).toEqual(file('/b'));
  });

  test('only the last `limit` views are kept', () => {
    const history = createViewHistory({ limit: 2 });
    history.visit(file('/a'));
    history.visit(file('/b'));
    history.visit(file('/c'));
    expect(history.back()).toEqual(file('/b'));
    expect(history.canBack()).toBe(false);
  });
});

describe('restoreView', () => {
  const sel = { uuid: 's', repo: 'r' };

  test('the followed selection again: follow it', () => {
    expect(restoreView(file('/s'), { paths: ['/s'], selected: sel })).toEqual({
      localPath: null,
      localNode: null,
      activeIndex: 0,
      nodeTrail: [],
    });
  });

  test('another of the selection’s paths: follow it at that path', () => {
    expect(restoreView(file('/t'), { paths: ['/s', '/t'], selected: sel }).activeIndex).toBe(1);
  });

  test('a file the selection has left: walked to, as a click on a tile', () => {
    expect(restoreView(file('/old'), { paths: ['/s'], selected: sel })).toEqual({
      localPath: '/old',
      localNode: null,
      activeIndex: 0,
      nodeTrail: [],
    });
  });

  test('a node below the selected node: follow it, the walk restored', () => {
    const view = node('s', ['x']);
    expect(restoreView(view, { paths: [], selected: sel })).toEqual({
      localPath: null,
      localNode: null,
      activeIndex: 0,
      nodeTrail: view.trail,
    });
  });

  test('a node the selection has left: shown in its place', () => {
    const view = node('old', ['x']);
    expect(restoreView(view, { paths: ['/s'], selected: sel })).toEqual({
      localPath: null,
      localNode: { uuid: 'old', repo: 'r' },
      activeIndex: 0,
      nodeTrail: view.trail,
    });
  });
});
