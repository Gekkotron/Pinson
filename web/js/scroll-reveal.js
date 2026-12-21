// Shows a pane's scrollbar only while the user scrolls it. A pane that scrolls itself (the synced
// lyrics follow the song) would otherwise flash its scrollbar on every one of those scrolls. The CSS
// hides the bar unless the pane has REVEAL_CLASS; this toggles that class.

export const REVEAL_CLASS = 'user-scroll';

const realClock = {
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (id) => clearTimeout(id),
};

/**
 * `show()` on user input: the class stays until `restMs` after the last input. `hide()` removes it at
 * once (call it right before the pane scrolls itself). `scrolled()` on every scroll event: it restarts
 * the rest only while the class is there, so dragging the scrollbar thumb (which sends scrolls but no
 * input events) keeps the bar shown, while the pane's own scrolls (after `hide()`) never show it. It
 * returns true for such a user scroll, so the caller can treat it as input too. `stop()` on unmount.
 */
export function scrollReveal(el, { restMs, clock = realClock }) {
  let timer = 0;
  const clear = () => {
    if (timer) clock.clearTimeout(timer);
    timer = 0;
  };
  const hide = () => {
    clear();
    el.classList.remove(REVEAL_CLASS);
  };
  const show = () => {
    clear();
    el.classList.add(REVEAL_CLASS);
    timer = clock.setTimeout(hide, restMs);
  };
  const scrolled = () => {
    if (!el.classList.contains(REVEAL_CLASS)) return false;
    show();
    return true;
  };
  return { show, hide, scrolled, stop: hide };
}
