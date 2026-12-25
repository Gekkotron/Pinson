// The Sources sheet of the lyrics view: which places lyrics come from, in what order, and whether to
// keep looking for word-by-word timing. Every change is saved at once.

import * as api from '../api.js';
import { listSaver, moveSource, oneAtATime, sourcesUpdate, switchSource, timedLoad, timingLabel } from '../lyrics-sources.js';
import { h, iconButton, sheet, toast } from '../ui.js';

/**
 * Opens the sheet; does nothing while it is already loading or open. `onSaved()` runs after each
 * saved change.
 */
export const openLyricsSources = oneAtATime(async (onSaved) => {
  let list;
  try {
    list = await timedLoad(api.lyricsSources);
  } catch (err) {
    toast(err.message);
    return;
  }
  const rows = h('ul', { class: 'lyrics-sources' });
  const said = h('p', { class: 'lyrics-sources-said', role: 'status' });

  const save = listSaver((l) => api.setLyricsSources(sourcesUpdate(l)), {
    onSaved,
    onError: async (err) => {
      toast(err.message);
      // Show what the server really has.
      list = await timedLoad(api.lyricsSources).catch(() => list);
      paint();
    },
  });
  const change = (next) => {
    list = next;
    paint();
    save(list);
  };

  const toggle = (label, on, props, onChange) =>
    h('button', { type: 'button', class: 'switch', role: 'switch', 'aria-checked': String(on), 'aria-label': label, onclick: () => onChange(!on), ...props });

  const moveButton = (s, by, disabled) => {
    const up = by < 0;
    const b = iconButton(up ? 'chevronUp' : 'chevronDown', `Move ${s.name} ${up ? 'up' : 'down'}`, () => {
      change(moveSource(list, s.id, by));
      said.textContent = `${s.name}: ${list.sources.findIndex((x) => x.id === s.id) + 1} of ${list.sources.length}`;
    });
    b.dataset.key = `${s.id}:${up ? 'up' : 'down'}`;
    b.disabled = disabled;
    return b;
  };

  const prefer = h('div', { class: 'lyrics-prefer' });

  function paint() {
    // The rows are rebuilt: the keyboard stays on the button it was on, or on the row's other
    // arrow when the source reached an end of the list.
    const key = document.activeElement && document.activeElement.dataset.key;
    const last = list.sources.length - 1;
    rows.replaceChildren(
      ...list.sources.map((s, i) =>
        h(
          'li',
          { class: 'lyrics-source' },
          h(
            'div',
            { class: 'lyrics-source-text' },
            h('span', { class: 'lyrics-source-name', text: s.name }),
            h('span', { class: 'lyrics-source-note', text: s.needsLogin && !s.configured ? 'Needs a login' : timingLabel(s.timing) }),
          ),
          moveButton(s, -1, i === 0),
          moveButton(s, 1, i === last),
          toggle(s.name, s.enabled, { disabled: !s.configured, 'data-key': `${s.id}:on` }, (on) => change(switchSource(list, s.id, on))),
        ),
      ),
    );
    prefer.replaceChildren(
      h(
        'div',
        { class: 'lyrics-source-text' },
        h('span', { class: 'lyrics-source-name', text: 'Prefer word-by-word' }),
        h('span', { class: 'lyrics-source-note', text: 'Keeps looking down the list when a source only has line-synced lyrics.' }),
      ),
      toggle('Prefer word-by-word', list.preferWordByWord, { 'data-key': 'prefer' }, (on) => change({ ...list, preferWordByWord: on })),
    );
    if (!key) return;
    const at = (k) => [...body.querySelectorAll('[data-key]')].find((b) => b.dataset.key === k && !b.disabled);
    const target = at(key) || at(key.replace(/:(up|down)$/, (_, d) => (d === 'up' ? ':down' : ':up')));
    if (target) target.focus({ preventScroll: true });
  }

  const body = h('div', {}, h('p', { class: 'lyrics-sources-hint', text: 'Asked from the top until one has synced lyrics.' }), rows, prefer, said);
  paint();
  await sheet(body, { title: 'Lyrics sources', closeButton: true }).closed;
});
