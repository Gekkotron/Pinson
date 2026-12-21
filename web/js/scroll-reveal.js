// Shows a pane's scrollbar only while the user scrolls it. A pane that scrolls itself (the synced
// lyrics follow the song) would otherwise flash its scrollbar on every one of those scrolls. The CSS
// hides the bar unless the pane has REVEAL_CLASS; this toggles that class.

export const REVEAL_CLASS = 'user-scroll';

/** A self-scroll is over once no scroll event came for this long (when no scrollend says so first). */
export const SELF_SCROLL_QUIET_MS = 200;
/**
 * A self-scroll is over this long after it started, whatever scroll events still come: longer than
 * a browser's smooth scroll, but a fixed deadline. A thumb drag that starts mid-scroll interrupts
 * that scroll and sends only scroll events (no input closes the window, and scrollend waits for the
 * release), so without it the drag would keep the window open and never count as the user.
 */
export const SELF_SCROLL_MAX_MS = 1000;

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
 * window, which `scrollEnded()` (scrollend), user input (`show()`), SELF_SCROLL_QUIET_MS without a
 * scroll event, or SELF_SCROLL_MAX_MS after it opened (scroll events never extend that) closes.
 * `scrolled()` on every scroll event: outside that window it restarts the rest only while the class
 * is there, so dragging the scrollbar thumb (scrolls but no input events) keeps the bar shown, while
 * the pane's own scrolls never show it. Inside the window it is never the user, even if a hover
 * re-showed the bar mid-scroll. It returns true for a user scroll, so the caller can treat it as
 * input too. `stop()` on unmount.
 */
export function scrollReveal(el, { restMs, clock = realClock }) {
  let timer = 0;
  let selfTimer = 0;
  let selfMaxTimer = 0;
  let selfScroll = false;
  const clear = () => {
    if (timer) clock.clearTimeout(timer);
    timer = 0;
  };
  const endSelfScroll = () => {
    if (selfTimer) clock.clearTimeout(selfTimer);
    if (selfMaxTimer) clock.clearTimeout(selfMaxTimer);
    selfTimer = 0;
    selfMaxTimer = 0;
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
    // Set once per self-scroll: scroll events push back only the quiet spell, never this.
    if (selfMaxTimer) clock.clearTimeout(selfMaxTimer);
    selfMaxTimer = clock.setTimeout(endSelfScroll, SELF_SCROLL_MAX_MS);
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
