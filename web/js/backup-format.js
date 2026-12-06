// Pure helpers for the Backup card on the Health page.

const count = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/** The toast after a restore, from `{ favorites, playlists, plays }` (how many of each were added). */
export function restoreSummary(report) {
  const parts = [
    report.favorites > 0 && count(report.favorites, 'favorite', 'favorites'),
    report.playlists > 0 && count(report.playlists, 'playlist', 'playlists'),
    report.plays > 0 && count(report.plays, 'play', 'plays'),
  ].filter(Boolean);
  if (!parts.length) return 'Nothing new: everything in this backup is already here.';
  const last = parts.pop();
  return `Added ${parts.length ? `${parts.join(', ')} and ${last}` : last}.`;
}
