// The Bass and Treble rows of Up next: levels in whole dB (see PUT /api/equaliser in docs/api.md).

/** The levels the rows offer, flat in the middle. The server takes any whole dB from -6 to 6. */
export const EQ_CHOICES = [-6, -3, 0, 3, 6];

/** "−6", "0", "+3": a sign on every non-zero level, with a real minus sign. */
export function eqLabel(db) {
  if (db > 0) return `+${db}`;
  if (db < 0) return `−${-db}`;
  return '0';
}

/** A copy of `eq` ({bass, treble}) with `band` set to `db`: the body PUT /api/equaliser wants. */
export function withLevel(eq, band, db) {
  return { bass: eq.bass, treble: eq.treble, [band]: db };
}
