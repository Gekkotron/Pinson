// Shows a pane's scrollbar only while the user scrolls it. A pane that scrolls itself (the synced
// lyrics follow the song) would otherwise flash its scrollbar on every one of those scrolls. The CSS
// hides the bar unless the pane has REVEAL_CLASS; this toggles that class.

export const REVEAL_CLASS = 'user-scroll';

/** A self-scroll is over once no scroll event came for this long (when no scrollend says so first). */
export const SELF_SCROLL_QUIET_MS = 200;

const realClock = {
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (id) => clearTimeout(id),
};

/**
 * `show()` on user input: the class stays until `restMs` after the last input. `hover()` on mouse
 * movement: shows the bar the same way (to grab it), but it is not a scroll. `hide()` removes the
 * class at once.
 *
 * `selfScrolling()` right before the pane scrolls itself: it hides the bar and opens a self-scroll
 * window, which `scrollEnded()` (scrollend), user input (`show()`), or SELF_SCROLL_QUIET_MS without a
 * scroll event closes. `scrolled()` on every scroll event: outside that window it restarts the rest
 * only while the class is there, so dragging the scrollbar thumb (scrolls but no input events) keeps
 * the bar shown, while the pane's own scrolls never show it. Inside the window it is never the user,
 * even if a hover re-showed the bar mid-scroll. It returns true for a user scroll, so the caller can
 * treat it as input too. `stop()` on unmount.
 */
export function scrollReveal(el, { restMs, clock = realClock }) {
  let timer = 0;
  let selfTimer = 0;
  let selfScroll = false;
  const clear = () => {
    if (timer) clock.clearTimeout(timer);
    timer = 0;
  };
  const endSelfScroll = () => {
    if (selfTimer) clock.clearTimeout(selfTimer);
    selfTimer = 0;
    selfScroll = false;
  };
  const quiet = () => {
    if (selfTimer) clock.clearTimeout(selfTimer);
    selfTimer = clock.setTimeout(endSelfScroll, SELF_SCROLL_QUIET_MS);
  };
  const hide = () => {
    clear();
    el.classList.remove(REVEAL_CLASS);
  };
  const hover = () => {
    clear();
    el.classList.add(REVEAL_CLASS);
    timer = clock.setTimeout(hide, restMs);
  };
  const show = () => {
    endSelfScroll();
    hover();
  };
  const selfScrolling = () => {
    hide();
    selfScroll = true;
    quiet();
  };
  const scrolled = () => {
    if (selfScroll) {
      quiet();
      return false;
    }
    if (!el.classList.contains(REVEAL_CLASS)) return false;
    hover();
    return true;
  };
  const stop = () => {
    endSelfScroll();
    hide();
  };
  return { show, hover, hide, selfScrolling, scrolled, scrollEnded: endSelfScroll, stop };
}
