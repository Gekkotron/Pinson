// Which control a sheet puts the keyboard on when it opens.

/** What can take the focus in a sheet's content, disabled or not (see `firstFocusable`). */
export const FOCUSABLE = 'button, [href], input, [tabindex="0"]';

/**
 * The first of `controls` (the matches of `FOCUSABLE`, in page order) that can take the focus: a
 * disabled one can't, and `focus()` on it would leave the keyboard behind the sheet. `null` when
 * none can.
 */
export const firstFocusable = (controls) => [...controls].find((c) => !c.disabled) || null;
