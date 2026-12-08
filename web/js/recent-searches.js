// Recent searches on the Search page: the same rules as the server (src/search_history.rs), so the
// list can change on screen at once while the server saves it.

/** How many searches the server keeps. */
export const KEEP = 50;

/** `q` trimmed, inner runs of whitespace made one space. */
export const tidyQuery = (q) => String(q ?? '').trim().split(/\s+/).filter(Boolean).join(' ');

/** Whether two searches are the same one: case and extra spaces don't count. */
export const sameSearch = (a, b) => tidyQuery(a).toLowerCase() === tidyQuery(b).toLowerCase();

/** `list` (`[{ query, searchedAt }]`, newest first) with `q` on top; a blank `q` returns `list` itself. */
export function addRecent(list, q, searchedAt) {
  const query = tidyQuery(q);
  if (!query) return list;
  return [{ query, searchedAt }, ...list.filter((r) => !sameSearch(r.query, query))].slice(0, KEEP);
}

/** `list` without the search `q`. */
export const removeRecent = (list, q) => list.filter((r) => !sameSearch(r.query, q));
