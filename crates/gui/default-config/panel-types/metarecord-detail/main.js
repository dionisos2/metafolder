// metarecord-detail panel: shows and edits all fields of selected_metarecord
// (doc "metarecord-detail panel").

import { byId, el, messageOf, openButton, pathText, valueEl } from '/__ui.js';
import { createListCursor } from '/__list-cursor.js';
import { createTypePicker, widgetFor, createPickRunner } from '/__value-widget.js';
import { loadSchema as loadSharedSchema, schemaTypes, templateFields } from '/__schema-template.js';
import { fileMenuItems, metarecordMenuItems, parentDir } from '/__file-actions.js';
import { createAnnotator } from './annotations.js';
import { createNavHistory } from './nav-history.js';
import { createNotes } from './notes.js';
import { registerBulkCommand } from './bulk-commands.js';
import { registerFieldCommand } from './field-commands.js';
import { createFieldCatalog, createValues } from './values.js';

/**
 * The selected metarecord's identity, as the other panels publish it.
 * @typedef {{uuid: string, repo: string, auto?: boolean}} Selection
 *
 * A metarecord with its fields, as `GET …/metarecords/:uuid` returns it.
 * @typedef {{uuid: string, version: number, fields: Field[]}} Loaded
 * @typedef {Metafolder.Field} Field
 *
 * A name/value pair read from the add-field form (no DB row, so no id).
 * @typedef {{name: string, value: Metafolder.Value}} FieldInput
 *
 * The value editor `widgetFor` builds.
 * @typedef {{element: HTMLElement, read: () => Metafolder.Value|Promise<Metafolder.Value>}} Widget
 *
 * The user schema, as the schema-template helpers read it.
 * @typedef {import('/__schema-template.js').Schema} Schema
 *
 * @param {ShadowRoot} root @param {MetafolderApi} metafolder
 */
export async function mount(root, metafolder) {
  const { daemon, workspace, commands, statusBar, bench, changes, config } = metafolder;
  // Status-message durations (config.toml `[panels]`), with the fallbacks used
  // before they were configurable.
  const { settings } = metafolder;
  const statusMessageMs = settings.statusMessageMs;
  const statusErrorMs = settings.statusErrorMs;

  /** @type {Selection|null} */
  let current = null;
  /** @type {Loaded|null} */
  let metarecord = null;
  /** @type {string|null} uuid last recorded in the recently-viewed list, to
   *  avoid re-touching the same record on a `metarecords:dirty` reload. */
  let lastViewedUuid = null;
  /** The DISPLAYED record's own file path(s), resolved from
   *  its `mfr_path` — deliberately NOT mirrored from `selected_paths`. The two
   *  are independent variables and a panel may move `selected_metarecord`
   *  alone (a reference followed here, a path-ref node, a duplicates row), so
   *  the mirror kept naming the record we came FROM: the right-click menu said
   *  one record in its "Metarecord" half and renamed/trashed another in its
   *  "File" half. Emptied on every load and refilled from the loaded record,
   *  so the worst case is a menu without file actions, never one aimed at the
   *  wrong file. */
  /** @type {Metafolder.WirePath[]} */
  let currentPaths = [];
  /** @type {string|null} the row being edited (its `rowKey`), or null */
  let editingField = null;
  /** What names a row: its name and its value — a metarecord never holds the
   *  same pair twice (doc "No duplicate rows"), and a row has no id.
   *  @param {Metafolder.Field} field */
  const rowKey = (field) => JSON.stringify([field.name, field.value]);
  let cursorIndex = -1; // keyboard cursor over the field rows (-1 = none)
  // The records shown, so back and forward (`history:prev self`, `history:next
  // self`) walk a chain of followed references.
  const navHistory = createNavHistory();

  const placeholder = byId(root, 'placeholder');
  const content = byId(root, 'content');
  const fieldRows = byId(root, 'field-rows');
  // The rows are index-aligned with `rowItems()`: moving the cursor retargets
  // the highlight instead of rebuilding the rows (doc "Moving the cursor").
  const fieldCursor = createListCursor({ containers: () => [fieldRows] });
  const metarecordHead = byId(root, 'metarecord-head');
  // The lines under the head: orphan, unplugged volume, watch, activity.
  const notes = createNotes({
    root,
    daemon,
    // `fs.exists`, not `fs.stat`: stat follows a symlink, so a broken one
    // read as gone and noted a present file as orphaned.
    exists: (path) => metafolder.fs.exists(path),
    shown: () => metarecord,
    render,
  });
  const errorBox = byId(root, 'error');
  const addForm = byId(root, 'add-form');
  const addValueSlot = byId(root, 'add-value');
  /** @type {Widget|null} the value editor for the picked type */
  let addWidget = null;
  /** @type {{annotate: (name: string, value: Metafolder.Value) => Promise<string|null>}|null}
   *  rebuilt per load (metarecords change under us) */
  let annotator = null;

  const addNameInput = () => byId(root, 'add-name', HTMLInputElement);

  // Value picker (doc "Value picker"): one runner per panel, shared by the
  // add-field form and the inline editors. `pickOpts(nameOf)` builds the
  // widget option that opens a picker seeded for the field being edited.
  const pickRunner = createPickRunner(metafolder);
  // A position is typed as a path, the command input's vocabulary (doc
  // "Field editor"), resolved in the field's own forest or hierarchy; a
  // further row of a hierarchy node that has its name, as its parent alone
  // (doc "Hierarchy references").
  /** @param {() => string} nameOf */
  const pickOpts = (nameOf) => {
    const name = hierarchyName(nameOf());
    return {
      pick: (/** @type {string} */ valueType) => pickRunner.run({ field: nameOf(), valueType }),
      path: {
        parse: async (/** @type {string} */ type, /** @type {string} */ raw) =>
          /** @type {Metafolder.Value} */ (
            await vocab.parse(await requireRepo(), nameOf(), type, raw)
          ),
        through: async (/** @type {string|null} */ parent, /** @type {string} */ leaf) =>
          vocab.pathThrough(await requireRepo(), nameOf(), parent, leaf),
      },
      parent:
        name === null
          ? undefined
          : {
              name,
              parse: async (/** @type {string} */ raw) =>
                vocab.parseParent(await requireRepo(), nameOf(), raw, name),
              pathOf: async (/** @type {string} */ uuid) =>
                vocab.parentRaw(await requireRepo(), nameOf(), uuid),
            },
    };
  };

  /** The one name of the hierarchy node the shown metarecord is in `field`,
   *  null when it is not one. @param {string} field */
  function hierarchyName(field) {
    for (const f of metarecord?.fields ?? []) {
      // A hierarchy name is typed text: its text.
      if (f.name === field && f.value.type === 'hierarchy_ref') return pathText(f.value.value.name);
    }
    return null;
  }

  /** The form's value widget follows the picked type — and, for a hierarchy
   *  node, the field named: a further parent is typed alone.
   *  @param {string} type */
  function setAddWidget(type) {
    addWidget = widgetFor(type, undefined, pickOpts(() => addNameInput().value.trim()));
    addValueSlot.replaceChildren(addWidget.element);
  }
  const addTypeButton = byId(root, 'add-type');
  const typePicker = createTypePicker(addTypeButton, 'string', setAddWidget);
  setAddWidget(typePicker.get());
  const forceBox = byId(root, 'force', HTMLInputElement);

  // A field name carries a single value type repo-wide (the daemon rejects a
  // conflicting one, and the schema may force one), so when the typed add-name
  // already has a type we restrict the picker to it — plus `nothing`, which is
  // always offerable (clearing a field to explicit absence keeps no type). The
  // type comes from the repo's field catalog (which merges in schema types).
  /** @returns {Promise<string|null>} */
  async function repoForAdd() {
    return /** @type {string|null} */ (
      current?.repo ?? (await workspace.get('active_repo')) ?? null
    );
  }
  async function requireRepo() {
    const repo = await repoForAdd();
    if (!repo) throw new Error('no active repository');
    return repo;
  }
  /** @param {string|null} type */
  function setTypeLock(type) {
    if (type) {
      typePicker.setAllowed([type, 'nothing']);
      if (typePicker.get() !== type && typePicker.get() !== 'nothing') typePicker.set(type);
      addTypeButton.title = `field "${addNameInput().value.trim()}" is ${type} — only ${type} or nothing`;
    } else {
      typePicker.setAllowed(null); // a new field name: every type is offered
      addTypeButton.title = '';
    }
  }
  async function syncTypeToName() {
    const repo = await repoForAdd();
    const name = addNameInput().value.trim();
    if (!repo || !name) return setTypeLock(null);
    const types = await catalog.read(repo);
    // The name may have changed while awaiting; re-read the current value.
    if (addNameInput().value.trim() !== name) return;
    setTypeLock(types.get(name) ?? null);
    // Whether the value is a parent alone follows the name.
    if (typePicker.get() === 'hierarchy_ref') setAddWidget('hierarchy_ref');
  }
  addNameInput().addEventListener('input', () => void syncTypeToName());

  /** Focuses an editor widget's first input (or the element itself).
   *  @param {Widget} widget */
  function focusWidget(widget) {
    const input = widget.element.querySelector('input');
    if (input) input.focus();
    else widget.element.focus();
  }

  /**
   * Restricts an in-place edit's type picker to the field's only acceptable
   * types: its established type (from the schema-aware catalog) plus `nothing`,
   * which is always allowed (clearing a field to explicit absence). With no
   * established type (a `nothing`-only field without a schema constraint), every
   * type is offered. When editing a `nothing` field that does have a known type,
   * pre-selects it so its value inputs show immediately.
   */
  /**
   * @param {{setAllowed: (list: string[]|null) => void, get: () => string,
   *          set: (type: string) => void}} picker
   * @param {string} name @param {string} currentType
   */
  async function applyEditTypeLock(picker, name, currentType) {
    // Falls back to the active repo so the lock also applies while staging a
    // new metarecord's fields (when `current` is still null).
    const repo = await repoForAdd();
    if (!repo) return;
    const type = (await catalog.read(repo)).get(name);
    if (typeof type === 'string') {
      picker.setAllowed([type, 'nothing']);
      if (currentType === 'nothing') picker.set(type); // swaps in the typed widget
    } else {
      picker.setAllowed(null);
    }
  }

  // The field catalogue and the value vocabulary (./values.js).
  const catalog = createFieldCatalog(daemon);
  const vocab = createValues({
    daemon,
    config,
    parseQuery: (dsl) => metafolder.query.parse(dsl),
  });

  /** @param {string} name */
  const isReserved = (name) => name.startsWith('mfr_');
  /** The `force` a write to `names` carries (doc "Reserved fields"): none for
   *  ordinary fields; for an `mfr_*` one, `force` when the panel's box is
   *  checked — and a refusal otherwise. Naming a reserved field is not the
   *  acknowledgement that the daemon may overwrite it: the box is.
   *  @param {...string} names @returns {{force?: true}} */
  function forceFor(...names) {
    const reserved = names.find(isReserved);
    if (reserved === undefined) return {};
    if (forceBox.checked) return { force: true };
    throw new Error(
      `"${reserved}" is a reserved field (mfr_*) — turn force on to write it ` +
        '(the "force (mfr_*)" box, or metarecord:toggle-force)',
    );
  }
  /** The same as a DELETE body, which is null when it carries nothing.
   *  @param {string} name */
  const forceBodyFor = (name) => (isReserved(name) ? forceFor(name) : null);
  /** Tells the other panels the metarecords changed, through `mf`: a
   *  command's run (doc "Command transactions"), or the panel's own API for a
   *  form. @param {MetafolderApi} mf */
  const dirty = (mf) => {
    vocab.forgetTreePaths(); // our own write may have moved a node in some forest
    return mf.workspace.set('metarecords:dirty', Date.now());
  };

  /** @param {string|null} message */
  function showError(message) {
    errorBox.textContent = message ?? '';
  }

  /** The URL of the loaded metarecord's resource layer. Only call it with a
   *  metarecord selected — every caller is behind a `current` check.
   *  @param {string} path */
  function api(path) {
    if (!current) throw new Error('no metarecord selected');
    return `/repos/${current.repo}/metarecords/${current.uuid}${path}`;
  }

  /** Follows a reference: the panel itself reacts to selected_metarecord.
   *  @param {string} uuid @param {string|null} [repo] */
  function openRef(uuid, repo = null) {
    const target = repo ?? current?.repo;
    if (!target) return;
    void workspace.set('selected_metarecord', { uuid, repo: target });
  }

  // ── Rendering ─────────────────────────────────────────────────────────

  function render() {
    bench.measure('mf:detail:render', renderNow);
  }

  function renderNow() {
    const hasContent = metarecord !== null;
    if (metarecord === null) notes.hide();
    placeholder.classList.toggle('hidden', hasContent);
    content.classList.toggle('hidden', !hasContent);
    // One button, two roles: it enables tracking + does the initial reconcile
    // while the record is unwatched, then becomes a plain subtree reconcile once
    // watched (staying visible, so reconcile is always reachable from here).
    const watchBtn = byId(root, 'watch-reconcile');
    watchBtn.hidden = metarecord === null;
    watchBtn.textContent = notes.needsWatch() ? 'Watch and reconcile' : 'Reconcile';
    byId(root, 'delete-metarecord', HTMLButtonElement).disabled = metarecord === null;
    updateNav();
    if (!hasContent) {
      metarecordHead.replaceChildren();
      return;
    }

    // `hasContent` above already established this, but only through a variable.
    const loaded = metarecord;
    if (!loaded) return;
    renderHead(loaded);
    fieldRows.replaceChildren(...rowItems().map(fieldRow));
  }

  /** @param {string} name @param {string} type */
  function nameCell(name, type) {
    return el('td', { class: 'name' }, name, ' ', el('span', { class: 'type' }, type));
  }

  /** The name cell of row `index`: its own — or, for the rows of a
   *  hierarchy node (doc "Hierarchy references"), one spanning them all,
   *  naming the node once; the following rows then have none.
   *  @param {Field} field @param {number} index @returns {HTMLElement|null} */
  function nameCellFor(field, index) {
    const items = rowItems();
    const group = items.filter((f) => f.name === field.name);
    if (!group.every((f) => f.value.type === 'hierarchy_ref')) {
      return nameCell(field.name, field.value.type);
    }
    if (items[index - 1]?.name === field.name) return null;
    const cell = nameCell(field.name, field.value.type);
    cell.rowSpan = group.length;
    if (field.value.type === 'hierarchy_ref') {
      cell.append(el('div', { class: 'node-name' }, field.value.value.name));
    }
    return cell;
  }

  /** A hierarchy row's value: its parent, a link reading as the parent's
   *  path, or the root. @param {Metafolder.TreeRef} position @param {string} field */
  function parentEl(position, field) {
    const { parent } = position;
    if (parent === null) return el('span', { class: 'parent' }, '↳ (root)');
    const link = el(
      'a',
      {
        href: '#',
        class: 'ref-link',
        onclick: (/** @type {Event} */ event) => {
          event.preventDefault();
          openRef(parent, null);
        },
      },
      parent,
    );
    const repo = current?.repo;
    if (repo) {
      void vocab
        .parentRaw(repo, field, parent)
        .then((path) => {
          link.textContent = path;
        })
        .catch(() => {});
    }
    return el('span', { class: 'parent' }, '↳ ', link);
  }

  /** @param {Field} field @param {number} index */
  function fieldRow(field, index) {
    const readonly = isReserved(field.name) && !forceBox.checked;
    const value = el('td', { class: 'value' });
    const ops = el('td', { class: 'ops' });

    if (editingField === rowKey(field)) {
      // Inline editor: a type picker drives the value widget, so a `nothing`
      // field can be given a type+value and a typed field cleared back to
      // `nothing`. The picker is restricted to the field's established type
      // (+ `nothing`) — the only types the daemon accepts for this name.
      const editPick = pickOpts(() => field.name);
      let widget = widgetFor(field.value.type, valuePayload(field.value), editPick);
      const slot = el('span', {}, widget.element);
      const typeButton = el('button', {});
      const picker = createTypePicker(typeButton, field.value.type, (type) => {
        widget = widgetFor(type, undefined, editPick);
        slot.replaceChildren(widget.element);
        focusWidget(widget);
      });
      void applyEditTypeLock(picker, field.name, field.value.type);
      // Keyboard: Enter confirms the edit, Escape cancels it.
      editKeys(value, () => void saveField(field, widget.read()), () => {
        editingField = null;
        render();
      });
      value.append(typeButton, ' ', slot);
      ops.append(
        el('button', { onclick: () => void saveField(field, widget.read()) }, 'OK'),
        el(
          'button',
          {
            onclick: () => {
              editingField = null;
              render();
            },
          },
          'Cancel',
        ),
      );
      queueMicrotask(() => focusWidget(widget));
    } else {
      if (field.value.type === 'hierarchy_ref') {
        value.replaceChildren(parentEl(field.value.value, field.name));
      } else {
        value.replaceChildren(valueEl(field.value, openRef));
        appendAnnotation(value, field);
      }
      ops.append(
        el(
          'button',
          {
            disabled: readonly,
            onclick: () => {
              editingField = rowKey(field);
              render();
            },
          },
          'Edit',
        ),
        el('button', { disabled: readonly, onclick: () => void deleteField(metafolder, field) }, 'Delete'),
      );
      // One more value of this field (doc "metarecord-detail panel"), on its
      // last row: a field holds several values — a hierarchy node one per
      // parent — and this is where a new one goes.
      if (rowItems()[index + 1]?.name !== field.name) {
        ops.append(
          el(
            'button',
            {
              class: 'add-value',
              title: `Add a value to "${field.name}"`,
              disabled: readonly,
              onclick: () => {
                cursorIndex = index;
                void openAddFor(field);
              },
            },
            '+',
          ),
        );
      }
    }
    const name = nameCellFor(field, index);
    return el(
      'tr',
      { class: [readonly && 'readonly', index === cursorIndex && 'cursor'] },
      ...(name ? [name] : []),
      value,
      ops,
    );
  }

  /** Confirm/cancel an inline edit from the keyboard (Enter / Escape).
   *  @param {HTMLElement} element @param {() => void} confirm @param {() => void} cancel */
  function editKeys(element, confirm, cancel) {
    element.addEventListener('keydown', (/** @type {KeyboardEvent} */ event) => {
      if (event.key === 'Enter') {
        event.preventDefault();
        event.stopPropagation();
        confirm();
      } else if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        cancel();
      }
    });
  }

  /** Fills in, asynchronously, the dim line under a reference value.
   *  @param {HTMLElement} cell @param {Field} field */
  function appendAnnotation(cell, field) {
    if (!annotator) return;
    const note = el('div', { class: 'annotation' });
    cell.append(note);
    void annotator.annotate(field.name, field.value).then((text) => {
      if (text !== null) note.textContent = text;
      else note.remove();
    });
  }


  // ── Keyboard cursor over the field rows ───────────────────────────────

  // The list the cursor walks: the loaded metarecord's fields.
  /** The rows of a field name together, in the order the names first come
   *  — a field is read as a whole, a hierarchy node as one name.
   *  @returns {Field[]} */
  function rowItems() {
    const fields = metarecord?.fields ?? [];
    /** @type {Map<string, Field[]>} */
    const byName = new Map();
    for (const f of fields) {
      const group = byName.get(f.name);
      if (group) group.push(f);
      else byName.set(f.name, [f]);
    }
    return [...byName.values()].flat();
  }
  /** Puts the field cursor on row `index`. @param {number} index */
  function selectRow(index) {
    cursorIndex = index;
    void fieldCursor.move(index);
  }
  /** @param {Field} item */
  function isRowReadonly(item) {
    return isReserved(item.name) && !forceBox.checked;
  }
  function editCursorRow() {
    const item = rowItems()[cursorIndex];
    if (!item || isRowReadonly(item)) return;
    editingField = rowKey(item);
    render();
  }
  function addToCursorRow() {
    const item = rowItems()[cursorIndex];
    if (!item || isRowReadonly(item)) return;
    return openAddFor(item);
  }
  /** @param {MetafolderApi} mf */
  function deleteCursorRow(mf) {
    const item = rowItems()[cursorIndex];
    if (!item || isRowReadonly(item)) return;
    return deleteField(mf, item);
  }

  // ── Operations ────────────────────────────────────────────────────────

  /** @returns {Promise<void>} */
  function load() {
    return bench.measure('mf:detail:load', loadNow);
  }

  /** Bumped per load: an answer applies only if its load is still the last,
   *  so a re-read overtaken by a move of the selection cannot put the record
   *  it read back on screen. */
  let loadSeq = 0;

  async function loadNow() {
    const seq = ++loadSeq;
    showError('');
    cursorIndex = -1;
    // The previous record's paths are wrong from here on: drop them before
    // anything can read them, and let fillPaths put the new ones back.
    currentPaths = [];
    const selection = current;
    if (!selection) {
      metarecord = null;
      render();
      return;
    }
    try {
      const loaded = /** @type {Loaded} */ (await daemon.call('GET', api('')));
      if (seq !== loadSeq) return;
      metarecord = loaded;
      annotator = createAnnotator({
        resolvePaths: (field, uuids) => daemon.treePaths(selection.repo, field, uuids),
        getMetarecords: async (uuids) =>
          Object.fromEntries(await daemon.metarecords(selection.repo, uuids)),
        refLabel: (field, uuid) => vocab.refLabel(selection.repo, field, uuid),
      });
    } catch (error) {
      if (seq !== loadSeq) return;
      metarecord = null;
      showError(messageOf(error));
    }
    // Record the view in the repo's recently-viewed list (GUI-side, no daemon
    // write) — only when the displayed record actually changed, so a
    // `metarecords:dirty` reload of the same record does not churn the list,
    // and only when the user chose it: a selection marked `auto`, which a
    // panel made by itself, is shown but not counted (doc "Why recently
    // viewed is kept by the GUI").
    if (metarecord && !selection.auto && metarecord.uuid !== lastViewedUuid) {
      lastViewedUuid = metarecord.uuid;
      void metafolder.recent.touch(selection.repo, metarecord.uuid);
    }
    notes.hide();
    render();
    void fillPaths(selection);
    void notes.fill(selection.repo);
  }

  /** The uuid and version, after the `↗` showing the file (doc "Opening a row").
   *  It publishes the displayed record's file first: following a reference
   *  moves `selected_metarecord` alone, so `selected_paths` may name another.
   *  @param {Metafolder.Metarecord} loaded */
  function renderHead(loaded) {
    metarecordHead.replaceChildren(
      openButton(
        'show',
        'Show in the viewer panel, in the other slot',
        async () => {
          await workspace.set('selected_paths', [currentPaths[0]]);
          await commands.invoke(['panel:open', 'other', 'viewer']);
        },
        { disabled: currentPaths.length > 0 ? undefined : 'No file or folder to show' },
      ),
      ` uuid ${loaded.uuid} — version ${loaded.version}`,
    );
  }

  /** Resolves the loaded record's own file path(s) for the file actions. Like
   *  the notes, it is fired and forgotten with a guard: a selection
   *  that moved on while the daemon answered must not have its paths
   *  overwritten by the previous record's.
   *  @param {Selection} selection */
  async function fillPaths(selection) {
    const shown = metarecord;
    if (!shown) return;
    const paths = await notes.recordPaths(selection.repo, shown);
    if (metarecord !== shown) return;
    currentPaths = paths;
    renderHead(shown);
  }

  /** @param {Field} field @param {Metafolder.Value|Promise<Metafolder.Value>} newValue */
  async function saveField(field, newValue) {
    if (!current) return;
    try {
      const value = await newValue;
      // One value of the field replaced by another: the row is named by the
      // value it holds.
      await daemon.call('PATCH', api(`/fields/${encodeURIComponent(field.name)}`), {
        value: field.value,
        to: value,
        ...forceFor(field.name),
      });
      editingField = null;
      await load();
      await dirty(metafolder);
    } catch (error) {
      showError(messageOf(error));
    }
  }

  /** @param {MetafolderApi} mf @param {Field} field */
  async function deleteField(mf, field) {
    if (!current) return;
    if (!confirm(`Delete field "${field.name}"?`)) return;
    try {
      await daemon.call('DELETE', api(`/fields/${encodeURIComponent(field.name)}`), {
        value: field.value,
        ...forceFor(field.name),
      });
      await load();
      await dirty(mf);
    } catch (error) {
      showError(messageOf(error));
    }
  }

  /** @returns {Promise<FieldInput>} */
  async function readAddForm() {
    const name = addNameInput().value.trim();
    if (!name) throw new Error('field name is required');
    if (!addWidget) throw new Error('no value widget');
    return { name, value: await addWidget.read() };
  }

  /** @param {boolean} replace */
  async function addField(replace) {
    showError('');
    try {
      const { name, value } = await readAddForm();
      if (!current) throw new Error('no metarecord selected');
      const force = forceFor(name);
      if (replace) {
        await daemon.call('PUT', api(`/fields/${encodeURIComponent(name)}`), { value, ...force });
      } else {
        await daemon.call('POST', api('/fields'), { name, value, ...force });
      }
      addForm.classList.remove('open');
      await load();
      await dirty(metafolder);
    } catch (error) {
      showError(messageOf(error));
    }
  }

  /** `repo`'s schema, from the cache every panel shares (null: no schema).
   *  @param {string} repo */
  function loadSchema(repo) {
    return loadSharedSchema(daemon, repo);
  }

  /** Creates a metarecord immediately (doc "metarecord-detail panel")
   *  and selects it, so every field-editing command applies to a live record
   *  from the start — there is no staged draft. A `type` seeds the schema's
   *  template fields; otherwise the record is created empty.
   *  @param {MetafolderApi} mf @param {string|null} type @param {Schema} schema */
  async function createMetarecord(mf, type, schema) {
    try {
      const repo = await repoForAdd();
      if (!repo) throw new Error('no active repository');
      const fields = type ? templateFields(schema, type) : [];
      const force = fields.some((f) => isReserved(f.name)) ? { force: true } : {};
      const created = /** @type {{uuid: string}} */ (
        await daemon.call('POST', `/repos/${repo}/metarecords`, { fields, ...force })
      );
      void statusBar.message(`Metarecord created: ${created.uuid.slice(0, 8)}…`, statusMessageMs);
      await mf.workspace.set('selected_metarecord', { uuid: created.uuid, repo });
      await dirty(mf);
    } catch (error) {
      showError(messageOf(error));
    }
  }

  /** No question: undo brings the metarecord back (doc "Confirming a
   *  trashing"). @param {MetafolderApi} mf */
  async function deleteEntry(mf) {
    if (!current) return;
    try {
      await daemon.call('DELETE', api(''));
      void statusBar.message('Metarecord deleted.', statusMessageMs);
      await mf.workspace.set('selected_metarecord', null);
      await dirty(mf);
    } catch (error) {
      showError(messageOf(error));
    }
  }

  /** Runs a reconcile scoped to `current`'s subtree and refreshes the view.
   *  Shared by watchAndReconcile and reconcileScoped. Throws on failure.
   *  @param {MetafolderApi} mf */
  async function runScopedReconcile(mf) {
    if (!current) return;
    const { repo, uuid } = current;
    void statusBar.message('Reconciling…', null);
    // One reconcile endpoint, scoped via `metarecord` (doc "Tasks"). It is
    // asynchronous: poll the task to completion (the task bar shows live
    // progress) before refreshing the view.
    const started = /** @type {{task_id: string}} */ (
      await daemon.call('POST', `/repos/${repo}/reconcile`, { metarecord: uuid })
    );
    /** @type {{status: string, error?: string|null, result?: unknown}} */
    let task;
    for (;;) {
      task = /** @type {{status: string, error?: string|null, result?: unknown}} */ (
        await daemon.call('GET', `/repos/${repo}/tasks/${started.task_id}`)
      );
      // Stopped from the task bar, a task ends `cancelled` and is evicted soon
      // after: polled on, it would only answer "no such task".
      if (['done', 'failed', 'cancelled'].includes(task.status)) break;
      await new Promise((resolve) => setTimeout(resolve, 300));
    }
    if (task.status === 'failed') throw new Error(task.error || 'reconcile failed');
    if (task.status === 'cancelled') void statusBar.message('Reconcile cancelled.', statusMessageMs);
    else void statusBar.message(`Reconcile done: ${JSON.stringify(task.result)}`, statusMessageMs);
    await load();
    await dirty(mf);
  }

  /** Enables tracking (`mf_watch = true`) on the selected metarecord, then runs
   *  the initial scoped reconcile. Used while the record is not yet watched.
   *  @param {MetafolderApi} mf */
  async function watchAndReconcile(mf) {
    if (!current) return;
    try {
      await daemon.call('PUT', api('/fields/mf_watch'), { value: { type: 'bool', value: true } });
      await runScopedReconcile(mf);
    } catch (error) {
      await statusBar.error(error, statusErrorMs);
    }
  }

  /** Re-runs the scoped reconcile on an already-watched metarecord (no write to
   *  `mf_watch`), so the detail panel keeps a reconcile affordance after the
   *  record is tracked. @param {MetafolderApi} mf */
  async function reconcileScoped(mf) {
    if (!current) return;
    try {
      await runScopedReconcile(mf);
    } catch (error) {
      await statusBar.error(error, statusErrorMs);
    }
  }

  // Edit guard (doc "Cross-panel selection"). An add in progress (form
  // open with a field name typed) counts, so switching metarecord asks before
  // discarding it — the add is bound to the metarecord being edited.
  function addFieldInProgress() {
    return addForm.classList.contains('open') && addNameInput().value.trim() !== '';
  }
  function isEditing() {
    return editingField !== null || addFieldInProgress();
  }
  function confirmDiscardIfEditing() {
    if (!isEditing()) return true;
    return confirm('Unsaved changes — discard and switch metarecord?');
  }

  // ── Field operations on the displayed metarecord (./field-commands.js) ──
  registerFieldCommand({
    metafolder,
    vocab,
    catalog,
    selection: () => current,
    record: () => metarecord,
    api,
    load,
    force: forceFor,
    forceBody: forceBodyFor,
    dirty,
  });

  // ── Bulk field-editing commands (./bulk-commands.js) ────────────────────
  registerBulkCommand({
    metafolder,
    vocab,
    catalog,
    repo: repoForAdd,
    shownRepo: () => current?.repo ?? null,
    force: forceFor,
    dirty,
    statusMessageMs,
  });

  // ── Wiring ──────────────────────────────────────────────────────────────

  // Buttons dispatch through their registered commands (so every control is
  // reachable from the palette/keyboard too).
  /** @param {string} name */
  const invoke = (name) => () => void commands.invoke([name]);
  byId(root, 'new-metarecord').addEventListener('click', invoke('metarecord:create'));
  byId(root, 'new-metarecord-placeholder').addEventListener('click', invoke('metarecord:create'));
  byId(root, 'delete-metarecord').addEventListener('click', invoke('metarecord:delete'));
  byId(root, 'watch-reconcile').addEventListener('click', () => {
    void commands.invoke(notes.needsWatch() ? ['metarecord:reconcile', 'watch'] : ['metarecord:reconcile']);
  });
  byId(root, 'show-add').addEventListener('click', invoke('metarecord:open-add-field'));
  byId(root, 'add-append').addEventListener('click', () => void addField(false));
  byId(root, 'add-set').addEventListener('click', () => void addField(true));
  byId(root, 'add-cancel').addEventListener('click', () => addForm.classList.remove('open'));
  forceBox.addEventListener('change', render);

  // Back and forward through the records shown (doc "metarecord-detail
  // panel"): the panel's history of the shell's `history:prev self` /
  // `history:next self` (doc "Input history"). The selection moves to the
  // record, and every panel following `selected_metarecord` picks it up.
  /** @param {'back'|'forward'|'last'} way */
  async function walkHistory(way) {
    const target =
      way === 'back' ? navHistory.back() : way === 'forward' ? navHistory.forward() : navHistory.last();
    if (target === null) {
      if (way === 'last') return; // at the newest already
      void statusBar.message(
        way === 'back' ? 'No previous metarecord.' : 'No next metarecord.',
        statusMessageMs,
      );
      return;
    }
    await workspace.set('selected_metarecord', target);
    // The move refused, to keep an edit: not one a later step should see.
    const now = /** @type {Selection|null} */ (await workspace.get('selected_metarecord'));
    if (now?.uuid !== target.uuid) navHistory.cancel();
  }
  // The ← → buttons before the head, greyed out when there is nowhere to go.
  /** @param {string} name */
  function navButton(name) {
    return /** @type {HTMLButtonElement} */ (root.querySelector(`button[data-nav="${name}"]`));
  }
  function updateNav() {
    navButton('back').disabled = !navHistory.canGoBack();
    navButton('forward').disabled = !navHistory.canGoForward();
  }
  navButton('back').addEventListener('click', () => void walkHistory('back'));
  navButton('forward').addEventListener('click', () => void walkHistory('forward'));
  /** @type {any} */ (root).mfPanelHistory = {
    prev: () => walkHistory('back'),
    next: () => walkHistory('forward'),
    last: () => walkHistory('last'),
  };

  void commands.register('metarecord:create', {
    label: 'Create a new metarecord',
    reveal: true,
    // The schema type is collected through the command input's completion
    // (doc "Interactive command arguments"): the completion lists the
    // schema's declared metarecord types, a blank answer creates an empty
    // record, and picking a type seeds its template fields. The record is
    // created immediately and selected, so every field-editing command applies
    // to it at once — there is no staged, not-yet-saved draft to get stuck in.
    args: [
      {
        name: 'schema',
        prompt: () => 'Metarecord schema? (blank for an empty metarecord)',
        complete: async () => {
          const repo = await repoForAdd();
          return repo ? schemaTypes(await loadSchema(repo)) : [];
        },
      },
    ],
    handler: async (mf, schema) => {
      const repo = await repoForAdd();
      const loaded = repo ? await loadSchema(repo) : null;
      // A blank answer is an empty record; a name the schema does not declare
      // is a mistake to report, not a blank (as `path-ref:add` does).
      const wanted = (schema ?? '').trim();
      if (wanted !== '' && !schemaTypes(loaded).includes(wanted)) {
        throw new Error(`unknown schema type: "${wanted}"`);
      }
      await createMetarecord(mf, wanted === '' ? null : wanted, loaded);
    },
  });
  void commands.register('metarecord:delete', {
    label: 'Delete the selected metarecord',
    handler: (mf) => deleteEntry(mf),
  });
  void commands.register('metarecord:reconcile', {
    label: "Reconcile the selected metarecord's subtree (`watch`: start tracking it first)",
    args: [
      {
        name: 'watch',
        optional: true,
        prompt: () => 'Start tracking it first? (watch)',
        complete: () => ['watch'],
      },
    ],
    handler: (mf, watch) => (watch === 'watch' ? watchAndReconcile(mf) : reconcileScoped(mf)),
  });
  /** Opens the add form on `field`'s name and type, for one more value of
   *  it: the `+` of its row, `metarecord:row-add`. @param {Field} field */
  async function openAddFor(field) {
    render();
    addForm.classList.add('open');
    addNameInput().value = field.name;
    const repo = await repoForAdd();
    const known = repo ? (await catalog.read(repo)).get(field.name) : undefined;
    const type = field.value.type !== 'nothing' ? field.value.type : (known ?? null);
    setTypeLock(type);
    // A fresh value of that type, even if the form was left on it.
    if (type) typePicker.set(type);
    if (addWidget) focusWidget(addWidget);
  }

  void commands.register('metarecord:open-add-field', {
    label: 'Open the add-field form on the selected metarecord',
    reveal: true,
    handler: async () => {
      addForm.classList.add('open');
      addNameInput().focus();
      const repo = await repoForAdd();
      if (repo) await catalog.read(repo); // read the catalog for the type lock
      void syncTypeToName();
    },
  });

  // Keyboard editing (doc "Commands"): every field/metarecord operation is a command,
  // so the panel is fully drivable without the mouse.
  // The field cursor, for the generic commands (doc "Generic panel commands").
  metafolder.provide({
    index: () => cursorIndex,
    count: () => rowItems().length,
    select: (_mf, index) => selectRow(index),
  });
  // Read again on `view:refresh` (doc "Generic panel commands"): a write made
  // outside the GUI (`mf`, a script) reaches this panel by no other way. An
  // edit in progress is asked about first, as when the selection moves.
  // The file of the metarecord shown, for the `file:` commands and the
  // clipboard (doc "File commands"): the workspace's selected paths, published
  // with the metarecord this panel follows.
  metafolder.provide({
    paths: async (mf) => {
      const value = await mf.workspace.get('selected_paths');
      return Array.isArray(value) ? value.filter((path) => typeof path === 'string') : [];
    },
    // A paste lands in the folder holding the file shown.
    pasteTarget: async (mf) => {
      const value = await mf.workspace.get('selected_paths');
      return Array.isArray(value) && typeof value[0] === 'string' ? parentDir(value[0]) : null;
    },
  });
  metafolder.provide({
    refresh: () => {
      if (!confirmDiscardIfEditing()) return;
      addForm.classList.remove('open');
      editingField = null;
      vocab.forgetTreePaths();
      return load();
    },
  });
  void commands.register('metarecord:row-edit', {
    label: 'Edit the field under the cursor',
    handler: editCursorRow,
  });
  void commands.register('metarecord:row-add', {
    label: 'Add a value to the field under the cursor',
    handler: addToCursorRow,
  });
  void commands.register('metarecord:row-delete', {
    label: 'Delete the field under the cursor',
    handler: (mf) => deleteCursorRow(mf),
  });
  void commands.register('metarecord:toggle-force', {
    label: 'Metarecord: toggle force (allow writing the reserved mfr_* fields)',
    handler: () => {
      forceBox.checked = !forceBox.checked;
      render();
      void statusBar.message(
        forceBox.checked ? 'force on — mfr_* fields can be written' : 'force off',
        statusMessageMs,
      );
    },
  });
  void commands.register('metarecord:cancel', {
    label: 'Cancel the current field edit or add form',
    log: false,
    handler: () => {
      editingField = null;
      addForm.classList.remove('open');
      render();
    },
  });

  // Keybindings for this panel live in keybindings.toml (when = "metarecord-detail").

  // Right-click menu: operations on the displayed metarecord (`current`). Copy
  // is side-effect-free; the mutating commands read `selected_metarecord`
  // (which is `current`) and confirm before acting (doc "Trash").
  metafolder.contextMenu.addDefaultItems(() => {
    const record = current;
    if (!record) return [];
    const hasFile = currentPaths.length > 0;
    // The shared "Metarecord" category, in the same order as everywhere else,
    // plus this panel's own reconcile/delete at its end.
    /** @type {Metafolder.MenuItem[]} */
    const items = metarecordMenuItems({
      metafolder,
      uuid: record.uuid,
      hasFile,
      trailing: [
        {
          label: notes.needsWatch() ? 'Enable tracking & reconcile' : 'Reconcile',
          command: 'metarecord:reconcile',
          action: () =>
            void commands.invoke(
              notes.needsWatch() ? ['metarecord:reconcile', 'watch'] : ['metarecord:reconcile'],
            ),
        },
        { label: 'Delete metarecord', command: 'metarecord:delete', action: () => void commands.invoke(['metarecord:delete']) },
      ],
    });
    // The "File" category (cut/copy/paste/rename/trash) when this
    // metarecord is backed by a file — shared with the file manager.
    if (record.repo && hasFile) {
      items.push(
        ...fileMenuItems({
          metafolder,
          repo: record.repo,
          path: currentPaths[0],
          onChanged: () => void workspace.set('metarecords:dirty', Date.now()),
        }),
      );
    }
    return items;
  });

  // The shell asks before losing an edit (doc "Edits in progress").
  metafolder.provide({
    unsaved: () => (isEditing() ? 'the metarecord being edited' : null),
    discard: () => {
      addForm.classList.remove('open');
      editingField = null;
    },
  });

  workspace.onChange('selected_metarecord', (value) => {
    if (!confirmDiscardIfEditing()) {
      // The user kept their edit: this move is not happening, so a `back()`
      // waiting for it must not swallow the next real one.
      navHistory.cancel();
      return;
    }
    // The discard was confirmed (or nothing was in progress): drop any add in
    // progress along with the rest of the edit state.
    addForm.classList.remove('open');
    editingField = null;
    const next = /** @type {Selection|null} */ (value ?? null);
    // Every move of the selection passes here, wherever it came from (a ref
    // click, a list row, a script) — the one place the back trail can see them.
    navHistory.record(current, next);
    updateNav();
    current = next;
    void load();
  });

  // Another panel changed metarecords (log revert, file-manager track, …):
  // reload — unless an edit is in progress.
  function onMetarecordsDirty() {
    vocab.forgetTreePaths();
    if (editingField !== null || addFieldInProgress()) return;
    void load();
  }
  workspace.onChange('metarecords:dirty', () => onMetarecordsDirty());

  // A daemon-side change nobody nudged the panels about (an ordered list's
  // move, a tag answer, a script, `mf`, the watcher) re-reads the record as
  // the nudge does. Any change of its repository, not only one naming it: the
  // record shows paths and reference labels, which spell other records'
  // names (doc "Daemon data in panels"). A change elsewhere still drops the
  // memoized forest paths, or the value completion would keep offering
  // positions that no longer exist.
  const unsubscribeChanges = changes.subscribe(({ repo: changedRepo }) => {
    if (current && changedRepo === current.repo) {
      metafolder.whenVisible(onMetarecordsDirty);
    } else {
      vocab.forgetTreePaths();
    }
  });

  current = /** @type {Selection|null} */ ((await workspace.get('selected_metarecord')) ?? null);
  await load();
  return () => unsubscribeChanges();
}

/** The payload a Value carries, or undefined for `nothing` (which has none) —
 *  what `widgetFor` seeds its inputs from.
 *  @param {Metafolder.Value} value */
function valuePayload(value) {
  return 'value' in value ? value.value : undefined;
}

/** The message of a thrown daemon error. */
